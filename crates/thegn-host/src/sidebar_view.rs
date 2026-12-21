//! Sidebar layout + paint: the single `build_sidebar` pass that both the
//! renderer and the mouse hit-test derive from, the row/rail line composers,
//! the metrics section, and the row context-menu overlay.
//!
//! Extracted from `chrome.rs` (which orchestrates the whole frame) so the
//! sidebar's view logic has a home that can grow — hit-testing, drag feedback
//! and the menu all live here, next to the geometry they depend on.

use termwiz::color::ColorAttribute;
use termwiz::surface::Surface;

use thegn_core::theme;

use crate::chrome::{
    FrameModel, S, col, draw_text, draw_text_bold, fill, focus_rgb, panel_rgb, theme_color,
    with_palette,
};
use crate::compositor::Rect;

/// Resolved sidebar row-display options, mirrored from `[ui]` config onto the
/// [`FrameModel`] so the pure row composers stay config-free (same pattern as
/// the other model-carried presentation flags). `Default` matches the config
/// defaults (everything on) so unit-built models render the full row.
/// Exception: `detail_when` defaults to `Focused` here so unit-built unfocused models keep one-row worktrees; production uses `from_ui` (config default `always`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarDisplay {
    pub emphasize: thegn_core::config::SidebarEmphasis,
    pub inactive_workspaces: thegn_core::config::InactiveWorkspaces,
    pub show_status_icon: bool,
    pub show_diff_stat: bool,
    pub show_ahead_behind: bool,
    pub show_pr_chip: bool,
    pub show_jj: bool,
    pub show_submodules: bool,
    pub focus_detail: thegn_core::config::FocusDetail,
    pub detail_when: thegn_core::config::DetailWhen,
    pub show_commits: bool,
    pub show_behind_base: bool,
    pub commit_badge: String,
    pub behind_badge: String,
    pub detail_fields: Vec<thegn_core::config::DetailEntry>,
    /// Whether an empty resolved list should show the default branch detail.
    pub detail_fields_branch_fallback: bool,
    pub detail_branch: bool,
    pub detail_branch_stat: bool,
    pub detail_pr: bool,
    pub icon_ahead: String,
    pub icon_behind: String,
    pub icon_status: String,
    /// Whether consecutive project blocks alternate their background tint
    /// (`[ui] sidebar_dividers`). Costs no layout rows — it replaced THE-64's
    /// blank separator row.
    pub dividers: bool,
    /// Placement of external worktrees (`[ui] sidebar_external_worktrees`).
    pub external_worktrees: thegn_core::config_ui::ExternalWorktrees,
    /// Label of the derived "Other" group row (`[ui] sidebar_other_group_label`).
    pub other_group_label: String,
    /// Whether the "Other" group starts collapsed (`[ui]
    /// sidebar_other_group_collapsed`) until the user toggles it.
    pub other_group_collapsed: bool,
    /// Entries a group shows before its "show more" row (`[ui]
    /// sidebar_group_row_limit`); `0` = no limit.
    pub group_row_limit: usize,
    /// Per-group overrides keyed by group label (`[ui]
    /// sidebar_group_row_limits`); `0` = no limit for that group.
    pub group_row_limits: std::collections::BTreeMap<String, usize>,
    /// Loose worktrees sharing a batch token fold into one row once at least
    /// this many share it (`[ui] sidebar_batch_group_min`); `0` = off.
    pub batch_group_min: usize,
    /// Days a finished pipeline stays in the sidebar (`[ui]
    /// sidebar_finished_pipeline_days`); `0` = never age out.
    pub finished_pipeline_days: u32,
}

impl Default for SidebarDisplay {
    fn default() -> Self {
        Self {
            emphasize: thegn_core::config::SidebarEmphasis::default(),
            inactive_workspaces: thegn_core::config::InactiveWorkspaces::default(),
            show_status_icon: true,
            show_diff_stat: true,
            show_ahead_behind: true,
            show_pr_chip: true,
            show_jj: true,
            show_submodules: true,
            focus_detail: thegn_core::config::FocusDetail::All,
            detail_when: thegn_core::config::DetailWhen::Focused,
            show_commits: true,
            show_behind_base: false,
            commit_badge: "{n}c".into(),
            behind_badge: "{n}b".into(),
            detail_fields: thegn_core::config::DetailField::default_order()
                .into_iter()
                .map(thegn_core::config::DetailEntry::Builtin)
                .collect(),
            detail_fields_branch_fallback: false,
            detail_branch: true,
            detail_branch_stat: true,
            detail_pr: true,
            icon_ahead: String::new(),
            icon_behind: String::new(),
            icon_status: String::new(),
            dividers: true,
            external_worktrees: thegn_core::config_ui::ExternalWorktrees::Group,
            other_group_label: "Other".into(),
            other_group_collapsed: true,
            // Exception: unit-built models carry no row limit (config default
            // 7), so fixtures with long groups keep every row.
            group_row_limit: 0,
            group_row_limits: std::collections::BTreeMap::new(),
            // Exception: unit-built models do not group batches (config
            // default 2), so fixtures with batch-named branches stay loose.
            batch_group_min: 0,
            // Exception: unit-built models never age pipelines out (config
            // default 7 days).
            finished_pipeline_days: 0,
        }
    }
}

impl SidebarDisplay {
    /// Snapshot the row-display options from `[ui]` config.
    pub fn from_ui(ui: &thegn_core::config::UiConfig) -> Self {
        Self {
            emphasize: thegn_core::config::SidebarEmphasis::default(),
            inactive_workspaces: thegn_core::config::InactiveWorkspaces::default(),
            show_status_icon: ui.sidebar_show_status_icon,
            show_diff_stat: ui.sidebar_show_diff_stat,
            show_ahead_behind: ui.sidebar_show_ahead_behind,
            show_pr_chip: ui.sidebar_show_pr_chip,
            show_jj: ui.sidebar_show_jj,
            show_submodules: ui.sidebar_show_submodules,
            focus_detail: ui.sidebar_focus_detail,
            detail_when: ui.sidebar_detail_when,
            show_commits: ui.sidebar_show_commits,
            show_behind_base: ui.sidebar_show_behind_base,
            commit_badge: ui.sidebar_commit_badge.clone(),
            behind_badge: ui.sidebar_behind_badge.clone(),
            detail_fields: ui.detail_entries_resolved(),
            detail_fields_branch_fallback: ui.detail_fields_use_branch_fallback(),
            detail_branch: ui.sidebar_detail_branch,
            detail_branch_stat: ui.sidebar_detail_branch_stat,
            detail_pr: ui.sidebar_detail_pr,
            icon_ahead: ui.sidebar_icon_ahead.clone(),
            icon_behind: ui.sidebar_icon_behind.clone(),
            icon_status: ui.sidebar_icon_status.clone(),
            dividers: ui.sidebar_dividers,
            external_worktrees: ui.sidebar_external_worktrees,
            // A blank label would leave a bare "(N)"; fall back to the default.
            other_group_label: match ui.sidebar_other_group_label.trim() {
                "" => "Other".into(),
                label => label.to_string(),
            },
            other_group_collapsed: ui.sidebar_other_group_collapsed,
            group_row_limit: ui.sidebar_group_row_limit,
            group_row_limits: ui.sidebar_group_row_limits.clone(),
            batch_group_min: ui.sidebar_batch_group_min,
            finished_pipeline_days: ui.sidebar_finished_pipeline_days,
        }
    }

    /// Snapshot `[ui]` row details and `[sidebar]` emphasis settings.
    pub fn from_config(config: &thegn_core::config::Config) -> Self {
        let mut display = Self::from_ui(&config.ui);
        display.emphasize = config.sidebar.emphasize;
        display.inactive_workspaces = config.sidebar.inactive_workspaces;
        display
    }

    /// The `ahead` marker glyph: the config override, or the caps default (`↑` /
    /// ASCII `^`).
    fn ahead_glyph(&self) -> String {
        if self.icon_ahead.is_empty() {
            crate::caps::active_glyphs().arrow_up.to_string()
        } else {
            self.icon_ahead.clone()
        }
    }

    /// The `behind` marker glyph: override or caps default (`↓` / `v`).
    fn behind_glyph(&self) -> String {
        if self.icon_behind.is_empty() {
            crate::caps::active_glyphs().arrow_down.to_string()
        } else {
            self.icon_behind.clone()
        }
    }

    /// The dirty-status marker glyph: override or caps default (`●` / `*`).
    pub(crate) fn status_glyph(&self) -> String {
        if self.icon_status.is_empty() {
            crate::caps::active_glyphs().dot_filled.to_string()
        } else {
            self.icon_status.clone()
        }
    }

    /// Whether a row's detail line shows, given focus and whether it's the
    /// cursor row.
    fn show_detail(&self, focused: bool, is_cursor: bool) -> bool {
        use thegn_core::config::FocusDetail;
        if self.focus_detail == FocusDetail::Off {
            return false;
        }
        if !focused && self.detail_when == thegn_core::config::DetailWhen::Focused {
            return false;
        }
        match self.focus_detail {
            FocusDetail::All => true,
            FocusDetail::Cursor => is_cursor,
            FocusDetail::Off => false,
        }
    }
}

/// A row context menu (item 27): a short list of actions scoped to the row the
/// cursor sat on when it opened.
#[derive(Debug, Clone, Default)]
pub struct RowMenu {
    /// Visible-row index the menu is anchored to (where it's drawn).
    pub anchor: usize,
    pub entries: Vec<RowMenuEntry>,
    pub cursor: usize,
    /// The stable pin_key of the row this menu was opened for.
    pub target_pin_key: String,
    /// The `workspace_slug` of that row. Some rows carry an empty `pin_key`
    /// (terminal-host headers, section headings), so the pin key alone can
    /// match a different row; the slug tells them apart.
    pub target_slug: String,
}

impl RowMenu {
    /// Whether `row` is the row this menu was opened for.
    pub fn targets(&self, row: &crate::sidebar::SidebarRow) -> bool {
        row.pin_key == self.target_pin_key && row.workspace_slug == self.target_slug
    }
}

#[derive(Debug, Clone)]
pub struct RowMenuEntry {
    pub label: String,
    /// A stable id the event loop dispatches on (e.g. "open", "close", "pin").
    /// Empty = a non-selectable separator rule.
    pub id: String,
    /// The keyboard shortcut that fires this action directly (rendered as a
    /// right-aligned chip) — the menu doubles as key discovery.
    pub key: Option<&'static str>,
    /// Destructive actions render red.
    pub danger: bool,
}

impl RowMenuEntry {
    pub fn new(id: &str, label: &str, key: Option<&'static str>) -> Self {
        RowMenuEntry {
            label: label.into(),
            id: id.into(),
            key,
            danger: false,
        }
    }

    #[must_use]
    pub fn danger(mut self) -> Self {
        self.danger = true;
        self
    }

    pub fn separator() -> Self {
        RowMenuEntry {
            label: String::new(),
            id: String::new(),
            key: None,
            danger: false,
        }
    }

    pub fn is_separator(&self) -> bool {
        self.id.is_empty()
    }
}

/// The nearest selectable entry index stepping from `from` by `dir` (+1/-1),
/// skipping separators; `from` itself is not required to be selectable.
/// Returns `from` unchanged when no selectable entry exists in that direction.
pub fn menu_step(entries: &[RowMenuEntry], from: usize, dir: i32) -> usize {
    let mut i = from as i64;
    loop {
        i += dir as i64;
        if i < 0 || i as usize >= entries.len() {
            return from;
        }
        if !entries[i as usize].is_separator() {
            return i as usize;
        }
    }
}

/// The `WORKSPACES` header row's title, and the width it occupies.
const HEADER_TITLE: &str = " WORKSPACES";

/// The sidebar row's remote-health cluster: the level dot, then the warning
/// text clipped to 18 cells when there is one.
pub(crate) fn remote_health_segs(
    level: thegn_core::remote_health::HealthLevel,
    note: Option<&str>,
    gl: &thegn_core::termcaps::GlyphSet,
) -> Vec<crate::seg::Seg> {
    use crate::seg::{Tok, seg, sp};
    use thegn_core::pipeline_report::display_cell;
    use thegn_core::remote_health::HealthLevel;
    let (tone, glyph) = match level {
        HealthLevel::Ok => (Tok::Hue(theme::Hue::Green), gl.dot_filled),
        HealthLevel::Warn => (Tok::Hue(theme::Hue::Amber), gl.dot_filled),
        HealthLevel::Unknown => (Tok::Slot(S::Faint), gl.dot_hollow),
    };
    let mut out = vec![seg(tone, glyph.to_string())];
    if let Some(note) = note.filter(|n| level != HealthLevel::Ok && !n.is_empty()) {
        out.push(sp(1));
        out.push(seg(
            tone,
            display_cell(&thegn_core::pipeline_report::display_clip(
                &display_cell(note),
                18,
            )),
        ));
    }
    out
}

/// The header-row sort chip on its own; a test shorthand for
/// `header_chips(..).sort`.
#[cfg(test)]
pub(crate) fn sort_chip(model: &FrameModel, rect: Rect) -> Option<(String, usize, usize)> {
    header_chips(model, rect).sort
}

/// The header row's chips, each as its label and painted x-range (`None`
/// when there is no room for it). Painted as `mode  layout  sort`,
/// right-aligned.
///
/// - **mode** (`full·focus` / `full·always` / `full·never`; clicking cycles
///   the sidebar full → rail → hidden, like `ToggleSidebar`) names the
///   sidebar's mode and its detail-line state (the runtime
///   `sidebar_display.focus_detail`, which carries the `i` override). It is
///   the first thing to give way: the full word, then the one-cell mode
///   glyph, then nothing.
///
/// - **sort** (`live`, `manual`, …; clicking opens the `s` menu) exists
///   because nothing else on screen names the active sort: the mode lived only
///   in the `s` menu, so a `live` sort silently reordering rows read as the
///   sidebar misbehaving rather than as a mode doing its job.
/// - **layout** (`flat` / `grouped`; clicking toggles it, like `g`) exists for
///   the same reason: someone who pressed `g` by accident was left with one
///   long list, no workspaces or folders, and nothing on screen saying why.
#[derive(Debug, Default)]
pub(crate) struct HeaderChips {
    pub mode: Option<(String, usize, usize)>,
    pub layout: Option<(String, usize, usize)>,
    pub sort: Option<(String, usize, usize)>,
}

/// The mode chip's detail word for the runtime detail state: the detail line
/// on the cursor row only (`focus`), on every row (`always`), or off
/// (`never`).
fn mode_detail_word(detail: thegn_core::config::FocusDetail) -> &'static str {
    use thegn_core::config::FocusDetail;
    match detail {
        FocusDetail::Cursor => "focus",
        FocusDetail::All => "always",
        FocusDetail::Off => "never",
    }
}

/// Columns between the layout chip and the sort chip. Two, because both chips
/// are plain words and one space would read them as a single phrase.
const CHIP_GAP: usize = 2;

/// **The only source of the header's chip geometry.** `draw_sidebar` paints
/// from it and `handlers::sidebar_mouse::on_left_press` hit-tests from it, so a
/// click can never land off the chip the user can see. This is the same
/// one-layout-pass contract `build_sidebar` holds for the rows below.
pub(crate) fn header_chips(model: &FrameModel, rect: Rect) -> HeaderChips {
    use unicode_width::UnicodeWidthStr;
    // The slim rail paints no header at all and is a handful of columns wide;
    // a mode word is illegible there, and a rail user has opted out of labels.
    if model.sidebar_rail {
        return HeaderChips::default();
    }
    // The filter input owns the header row while filtering. It is a live text
    // field that grows to the right, so a right-aligned chip beside it is a
    // collision waiting to happen — and while filtering, the order question is
    // moot anyway. Returns the instant the filter clears.
    if model.sidebar_filtering || !model.sidebar_filter.is_empty() {
        return HeaderChips::default();
    }

    // Degrade by budget, never by truncation: a half-word mode name reads as a
    // rendering bug, so qualifiers and whole chips drop out rather than clip.
    let mode = model.sidebar_sort.as_str();
    let sort_full = if model.sidebar_sort_frozen {
        format!("{mode} hold ")
    } else {
        format!("{mode} ")
    };
    let sort_bare = format!("{mode} ");
    let layout = if model.sidebar_flat {
        "flat"
    } else {
        "grouped"
    };

    // Which chip gives way first depends on the layout. Grouped is the default
    // and the chip there is only a signpost, so it goes before anything the
    // sort chip says. Flat is the state people get stuck in, so there it is
    // the last thing on the row to go.
    let s_full = Some(sort_full.as_str());
    let s_bare = Some(sort_bare.as_str());
    let base: [(Option<&str>, Option<&str>); 4] = if model.sidebar_flat {
        [
            (Some(layout), s_full),
            (Some(layout), s_bare),
            (Some(layout), None),
            (None, None),
        ]
    } else {
        [
            (Some(layout), s_full),
            (None, s_full),
            (None, s_bare),
            (None, None),
        ]
    };
    // The mode chip goes first: its full word, then the bare `full`, both
    // only beside the widest form of the other two chips. A word, never a
    // glyph: a half-block filled its cell and read brighter than its peers.
    let gl = crate::caps::active_glyphs();
    let mode_full = format!(
        "full{}{}",
        gl.middot,
        mode_detail_word(model.sidebar_display.focus_detail)
    );
    let (l0, s0) = base[0];
    let candidates = [(Some(mode_full.as_str()), l0, s0), (Some("full"), l0, s0)]
        .into_iter()
        .chain(base.into_iter().map(|(l, s)| (None, l, s)));
    // One column of breathing room between the title and the chips.
    let budget = rect.cols.saturating_sub(HEADER_TITLE.width() + 1);
    for (m, l, s) in candidates {
        let words = [m, l, s];
        let present = words.iter().flatten().count();
        // The sort label carries its own trailing space; without it, keep one
        // column so the rightmost word never touches the column edge.
        let tail = usize::from(present > 0 && s.is_none());
        let total = words.iter().flatten().map(|w| w.width()).sum::<usize>()
            + CHIP_GAP * present.saturating_sub(1)
            + tail;
        if total > budget {
            continue;
        }
        // Right-aligned against the FULL width: the header sits above
        // `list_y`, so the scrollbar gutter `build_sidebar` reserves for the
        // rows does not narrow this row. Placed right to left.
        let mut x = rect.x + rect.cols - tail;
        let mut spans: [Option<(String, usize, usize)>; 3] = [None, None, None];
        for (slot, word) in spans.iter_mut().zip(words).rev() {
            if let Some(w) = word {
                let ww = w.width();
                x -= ww;
                *slot = Some((w.to_string(), x, ww));
                x = x.saturating_sub(CHIP_GAP);
            }
        }
        let [mode_span, layout_span, sort_span] = spans;
        return HeaderChips {
            mode: mode_span,
            layout: layout_span,
            sort: sort_span,
        };
    }
    HeaderChips::default()
}

pub fn draw_sidebar(surface: &mut Surface, rect: Rect, model: &FrameModel) {
    fill(surface, rect, col(S::Panel));
    if rect.cols == 0 || rect.rows == 0 {
        return;
    }
    // The slim rail is its own compact language (activity dot + initial); the
    // full panel renders the header, the laid-out rows, metrics, and menu.
    if model.sidebar_rail {
        draw_sidebar_rail(surface, rect, model);
        return;
    }
    let accent = theme_color(model.accent_or_default());

    // Header: the live filter input, or the "WORKSPACES" section title — in
    // the accent so the column titles pop against the tinted zone.
    if model.sidebar_filtering || !model.sidebar_filter.is_empty() {
        let header = format!(" /{}", model.sidebar_filter);
        draw_text(
            surface,
            rect.x,
            rect.y,
            &header,
            accent,
            col(S::Panel),
            rect.cols,
        );
    } else {
        draw_text_bold(
            surface,
            rect.x,
            rect.y,
            HEADER_TITLE,
            col(S::Text),
            col(S::Panel),
            rect.cols,
        );
        // The active sort, right-aligned and quiet — the answer to "why did
        // that row move?" without opening the `s` menu. Brighter while held so
        // the two states are distinguishable at a glance.
        let chips = header_chips(model, rect);
        if let Some((label, x, cols)) = chips.sort {
            let fg = if model.sidebar_sort_frozen {
                col(S::Dim)
            } else {
                col(S::Faint)
            };
            draw_text(surface, x, rect.y, &label, fg, col(S::Panel), cols);
        }
        // The layout, in the accent while flat. Flat is the non-default state
        // and the one people get stuck in, so it should read as a mode that is
        // switched on, with the fix a click away.
        if let Some((label, x, cols)) = chips.layout {
            let fg = if model.sidebar_flat {
                accent
            } else {
                col(S::Faint)
            };
            draw_text(surface, x, rect.y, &label, fg, col(S::Panel), cols);
        }
        // The sidebar mode, quiet like the grouped signpost: it names a
        // state, and a click on it cycles full → rail → hidden.
        if let Some((label, x, cols)) = chips.mode {
            draw_text(surface, x, rect.y, &label, col(S::Dim), col(S::Panel), cols);
        }
    }

    // One layout pass: the renderer and the click hit-test (`sidebar_hits`)
    // both derive geometry from `build_sidebar`, so paint and clicks can never
    // drift apart (the same contract the panel uses via `build_panel`).
    let frame = build_sidebar(model, rect, model.sidebar_scroll);
    for p in &frame.rows {
        // `draw_lines` fills the placement's full width in ONE bg, so a lead
        // gap left on the row's own band would just read as a TALLER band —
        // two abutting collapsed workspaces would merge into one. Split the
        // paint: the gap goes on the plain list background (the break between
        // workspaces), the row itself on `bg`. `content_cols` stops short of
        // the scrollbar gutter when one is reserved.
        let gap = p.lead_gap;
        if gap > 0 {
            crate::seg::draw_lines(
                surface,
                Rect {
                    x: rect.x,
                    y: p.y,
                    cols: frame.content_cols,
                    rows: gap,
                },
                &p.lines[..gap],
                crate::seg::Tok::Slot(S::Panel),
            );
        }
        crate::seg::draw_lines(
            surface,
            Rect {
                x: rect.x,
                y: p.y + gap,
                cols: frame.content_cols,
                rows: p.height - gap,
            },
            &p.lines[gap..],
            p.bg,
        );
        // Left-edge accent bar marks the cursor row and spans its full height
        // (including the expanded detail line), starting BELOW the lead gap so
        // the bar marks the row, not the space above it. It persists when the
        // sidebar loses focus but dims — bright focus color while focused, a
        // muted focus-over-panel tint otherwise — so a resting selection is
        // still visible without being mistaken for focus.
        if p.cursor_bar {
            let bar_fg = if model.sidebar_focused {
                col(S::Focus)
            } else {
                theme_color(&theme::blend_over(&focus_rgb(), &panel_rgb(), 0.5))
            };
            let bar = crate::caps::active_glyphs().half_block_r;
            for dy in p.lead_gap..p.height {
                draw_text(surface, rect.x, p.y + dy, bar, bar_fg, tok_col(p.bg), 1);
            }
        }
    }

    if let Some(mrect) = frame.metrics {
        draw_metrics_section(surface, mrect, model);
    }

    if let Some(hrect) = frame.hints {
        draw_sidebar_hints(surface, hrect, &model.sidebar_hints);
    }

    draw_sidebar_overflow(surface, &frame, model);

    // Live drag affordance: an accent insertion rule at the drop boundary
    // (the target-row highlight rides `row_bg`). Painted over the rows but
    // under the menu.
    if let Some(drag) = &model.sidebar_drag {
        let rule_y = match drag.spot {
            DragSpotViz::InsertBefore(i) => frame
                .rows
                .iter()
                .find(|p| p.visible_index == i)
                .map(|p| p.y),
            DragSpotViz::InsertAfter(i) => frame
                .rows
                .iter()
                .find(|p| p.visible_index == i)
                .map(|p| p.y + p.height),
            _ => None,
        };
        if let Some(y) = rule_y.filter(|y| *y < rect.y + rect.rows) {
            let rule = crate::caps::active_glyphs()
                .box_h
                .repeat(frame.content_cols);
            draw_text(
                surface,
                rect.x,
                y,
                &rule,
                col(S::Focus),
                col(S::Panel),
                frame.content_cols,
            );
        }
    }

    // Row context menu overlay (item 27) — painted last so it stacks above the
    // rows and the metrics section.
    if let Some(menu) = &model.sidebar_menu {
        draw_row_menu(surface, rect, &frame, menu, accent);
    }
}

/// Where the row menu paints: anchored just under its target row's *rendered*
/// placement (so scroll offset and two-line detail rows are respected), clamped
/// so the visible menu rows fit inside the sidebar rect. Shared by paint and
/// the mouse hit-test so clicks can never drift from pixels.
pub(crate) fn menu_rect(rect: Rect, frame: &SidebarFrame, menu: &RowMenu) -> Rect {
    let below = frame
        .rows
        .iter()
        .find(|p| p.visible_index == menu.anchor)
        .map(|p| p.y + p.height)
        // Anchor row scrolled off: fall back to the top of the list area.
        .unwrap_or(rect.y + 2);
    let (_, rows) = menu_window(menu.entries.len(), menu.cursor, rect.rows);
    let max_top = (rect.y + rect.rows).saturating_sub(rows).max(rect.y);
    Rect {
        x: rect.x,
        y: below.clamp(rect.y, max_top),
        cols: rect.cols,
        rows,
    }
}

/// The menu entries shown in a bounded viewport and the first entry's index.
/// The selected entry stays in the viewport as the cursor moves past its end.
pub(crate) fn menu_window(
    entry_count: usize,
    cursor: usize,
    visible_rows: usize,
) -> (usize, usize) {
    let rows = entry_count.min(visible_rows);
    if rows == 0 {
        return (0, 0);
    }
    let cursor = cursor.min(entry_count - 1);
    (cursor.saturating_add(1).saturating_sub(rows), rows)
}

/// Resolve a screen row in the menu viewport back to its full entry index.
pub(crate) fn menu_entry_at(menu: &RowMenu, menu_rect: Rect, screen_y: usize) -> Option<usize> {
    if screen_y < menu_rect.y || screen_y >= menu_rect.y + menu_rect.rows {
        return None;
    }
    let (start, _) = menu_window(menu.entries.len(), menu.cursor, menu_rect.rows);
    Some(start + screen_y - menu_rect.y)
}

/// The column (from the rail's left edge) of the rail-mode glyph on row 0:
/// the same column the rows' activity dots use.
const RAIL_MODE_GLYPH_X: usize = 1;

/// The slim collapsed rail: one row per visible row of EVERY kind
/// (workspaces, folders, hosts, terminals, banners), an activity dot in
/// its state color plus the first letter of the label. `model.sidebar_scroll`
/// keeps the cursor in view.
fn draw_sidebar_rail(surface: &mut Surface, rect: Rect, model: &FrameModel) {
    // Row 0: the rail-mode glyph (`sidebar_geom_from` starts the rail's rows
    // one row lower for it). A click there cycles the mode, like the full
    // sidebar's header chip.
    if rect.cols > RAIL_MODE_GLYPH_X {
        draw_text(
            surface,
            rect.x + RAIL_MODE_GLYPH_X,
            rect.y,
            crate::caps::active_glyphs().sidebar_mode_rail,
            col(S::Dim),
            col(S::Panel),
            1,
        );
    }
    let frame = build_sidebar(model, rect, model.sidebar_scroll);
    for p in &frame.rows {
        crate::seg::draw_lines(
            surface,
            Rect {
                x: rect.x,
                y: p.y,
                cols: frame.content_cols,
                rows: p.height,
            },
            &p.lines,
            p.bg,
        );
    }
}

/// A laid-out sidebar row: which visible-row it is, where it sits, how tall it
/// is, and the composed line(s) + background to paint. The cursor row may be
/// two lines tall (the expanded detail tier); a section heading carries a
/// leading blank gap.
pub(crate) struct SidebarPlacement {
    pub visible_index: usize,
    pub y: usize,
    pub height: usize,
    /// Blank lines at the head of `lines`: the banner's breathing gap this
    /// placement owns. Paint renders them on the plain list background (not
    /// `bg`), and the mouse path gates the caret cell below them. 0 in rail
    /// mode and whenever the clipped-tail trim dropped the gap.
    pub lead_gap: usize,
    pub lines: Vec<crate::seg::Line>,
    pub bg: crate::seg::Tok,
    pub cursor_bar: bool,
    /// The painted merge-queue token's half-open x-range, when this is a full
    /// workspace row. Kept beside the composed line so mouse hits use the
    /// exact right-aligned geometry that paint used.
    pub mq_span: Option<(usize, usize)>,
}

/// The scroll affordance gutter: a 1-column proportional bar on the sidebar's
/// right edge, present ONLY when the list overflows its window (and never in
/// rail mode — 4 columns cannot spare one). Its column is excluded from
/// [`SidebarFrame::content_cols`], so a right-aligned badge cluster can never
/// collide with it.
///
/// Hit-testing is unaffected by construction: `hit_rows` maps `frame.rows` only
/// and resolves `caret_x` from the LEFT edge, and `row_at` is y-only — so
/// reserving the right edge cannot move a click. A click on the gutter resolves
/// to the row beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Scrollbar {
    pub x: usize,
    pub y: usize,
    pub rows: usize,
    pub thumb_y: usize,
    pub thumb_rows: usize,
}

/// A "there is more here" count chip. It is an OVERLAY, never a row: it takes
/// no layout budget (reserving one would shrink `list_rows`, which is the very
/// thing that hid the tail, and would feed back into the scroll clamp) and it
/// is not in [`SidebarFrame::rows`], so `hit_rows`/`row_at`/`menu_rect` never
/// see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OverflowChip {
    /// The 1-row rect to paint into, right-aligned inside the sidebar column.
    pub rect: Rect,
    /// How many visible rows are hidden in that direction.
    pub hidden: usize,
}

/// The result of one sidebar layout pass: the on-screen row placements, the
/// (clamped) scroll offset actually used, and the metrics section rect (full
/// mode only). Pure — the renderer paints it and the mouse path hit-tests it.
pub(crate) struct SidebarFrame {
    pub rows: Vec<SidebarPlacement>,
    #[allow(dead_code)] // the offset this pass used; asserted in tests
    pub scroll: usize,
    pub metrics: Option<Rect>,
    /// The navigation-hints footer rect — revealed only while the sidebar is
    /// focused (and the list has room), sitting above the metrics section.
    pub hints: Option<Rect>,
    /// What this layout pass could and could not show; the affordances below
    /// are derived from it.
    #[allow(dead_code)] // used in tests
    pub window: SidebarWindow,
    /// Columns available to row content — `rect.cols`, minus the scrollbar
    /// gutter when one is reserved.
    pub content_cols: usize,
    pub scrollbar: Option<Scrollbar>,
    /// Rows scrolled off the top / clipped off the bottom, as paintable chips.
    pub overflow_above: Option<OverflowChip>,
    pub overflow_below: Option<OverflowChip>,
}

/// The per-visible-row heights [`build_sidebar`] will lay out for `model` in
/// `rect`, plus the window geometry around them. The SINGLE definition of the
/// sidebar's vertical budget, shared by the layout pass and the event loop's
/// scroll math. Composes nothing — no `Line`, no allocation per row beyond the
/// heights vector itself — so the loop can call it on the input path without
/// turning a `Panes` frame into a `Full` one.
pub(crate) struct SidebarGeom {
    pub heights: Vec<usize>,
    pub list_y: usize,
    pub list_rows: usize,
    pub cursor: usize,
    /// The two `show_detail` inputs, frozen for the life of a drag gesture.
    /// Carried as fields (not re-derived) so the compose pass and any loop-side
    /// caller agree — see [`SidebarLayoutLock`].
    pub detail_focused: bool,
    pub detail_cursor: usize,
    pub metrics: Option<Rect>,
}

/// The vertical budget + row heights for `model` in `rect`, without composing
/// anything. See [`SidebarGeom`]. The event loop uses this to resolve a scroll
/// offset on the input path; [`build_sidebar`] uses it as its first step, so
/// there is exactly one definition of a row's height.
pub(crate) fn sidebar_geom(model: &FrameModel, rect: Rect) -> SidebarGeom {
    let visible: Vec<&crate::sidebar::SidebarRow> =
        model.sidebar_rows.iter().filter(|r| r.visible).collect();
    sidebar_geom_from(model, rect, &visible)
}

/// Blank rows laid out ABOVE visible row `i`, before its own lines. The single
/// source for the height pass, the compose pass and hit-testing — they must
/// agree or `build_sidebar`'s `debug_assert_eq!` fires.
fn lead_gap_rows(model: &FrameModel, visible: &[&crate::sidebar::SidebarRow], i: usize) -> usize {
    use crate::sidebar::RowKind;
    if model.sidebar_rail || i == 0 {
        return 0;
    }
    match visible[i].kind {
        RowKind::SectionHeading => 1, // pre-existing breathing gap
        // A workspace header used to own a blank separator row here (THE-64).
        // The repo boundary is now carried by the alternating block tint
        // (`block_parity` + `row_bg`), which says the same thing in colour and
        // costs no screen rows — on a tree of a dozen-plus repos the gaps alone
        // were eating a sixth of the column.
        _ => 0,
    }
}

/// Whether the alternating project-block tint is active (`[ui]
/// sidebar_dividers`). Unlike the blank row it replaced, a background fill
/// costs no layout rows — so it stays on while filtering and in the rail,
/// where the gap was suppressed.
fn tint_on(model: &FrameModel) -> bool {
    model.sidebar_display.dividers
}

/// Which body tint each visible row takes: `false` = [`S::Panel`], `true` =
/// [`S::PanelAlt`]. Consecutive project blocks alternate so two abutting repos
/// never read as one list.
///
/// A **block** is a header row (workspace or terminal-host group) plus every
/// row under it until the next header — so a repo's worktrees, its
/// `Merging`/`Merged` folders and its `Pipelines` folder all share one tint and
/// read as one thing. A `SectionHeading` (the `TERMINALS` banner) resets the
/// counter, so that section always opens on the base tint whatever the project
/// list above it ended on.
///
/// Derived from the VISIBLE slice, after pins, reordering and filtering, which
/// is the order actually painted — and computed for the whole list rather than
/// the on-screen window, because [`build_sidebar`] paints from a scroll offset
/// and a window-local parity would flip a block's tint as the list scrolled.
fn block_parity(visible: &[&crate::sidebar::SidebarRow]) -> Vec<bool> {
    use crate::sidebar::RowKind;
    let mut out = Vec::with_capacity(visible.len());
    let mut blocks = 0usize;
    for row in visible {
        match row.kind {
            RowKind::SectionHeading => blocks = 0,
            RowKind::Workspace | RowKind::TerminalHost => blocks += 1,
            _ => {}
        }
        // `blocks` counts from 1 at the first header, so the first block takes
        // the base tint and rows above any header (a banner) do too.
        out.push(blocks > 0 && blocks.is_multiple_of(2));
    }
    out
}

/// The worktree title line's text before any batch-prefix strip.
pub(crate) fn row_title(window_title: Option<&str>, row: &crate::sidebar::SidebarRow) -> String {
    crate::sidebar::compose_row_label(window_title, crate::sidebar::row_display_branch(row))
}

/// [`sidebar_geom`] with the visible-row slice already filtered — so
/// `build_sidebar` doesn't collect it twice.
fn sidebar_geom_from(
    model: &FrameModel,
    rect: Rect,
    visible: &[&crate::sidebar::SidebarRow],
) -> SidebarGeom {
    let rail = model.sidebar_rail;
    // The full panel reserves a header + blank row at the top and a metrics
    // section at the bottom; the rail reserves only row 0, for its mode glyph.
    let (head_rows, metrics_rows) = if rail {
        (1, 0)
    } else {
        let m = if rect.rows > 10 && !model.metrics.targets.is_empty() {
            6.min(rect.rows.saturating_sub(4))
        } else {
            0
        };
        (2, m)
    };
    let metrics = (metrics_rows > 0).then_some(Rect {
        x: rect.x,
        y: rect.y + rect.rows - metrics_rows,
        cols: rect.cols,
        rows: metrics_rows,
    });
    let list_y = rect.y + head_rows;
    let list_rows = rect.rows.saturating_sub(head_rows + metrics_rows);
    let cursor = if visible.is_empty() {
        0
    } else {
        model.sidebar_selected.min(visible.len() - 1)
    };

    // The two inputs to `show_detail`, frozen for the life of a drag gesture.
    // Derived ONCE and carried as fields: the height pass and the compose pass
    // must agree or the `debug_assert_eq!` between them fires in debug builds.
    let (detail_focused, detail_cursor) = match &model.sidebar_drag_lock {
        Some(l) => (
            l.detail_focused,
            l.detail_cursor.min(visible.len().saturating_sub(1)),
        ),
        None => (model.sidebar_focused, cursor),
    };

    // Heights WITHOUT composing: every visible row used to be fully composed
    // (~10 allocations each) before the scroll clamp threw the off-screen ones
    // away — O(all worktrees) waste on every Full frame. The only
    // variable-height cases are a Worktree row's detail tier (probed via
    // `detail_has_content` when `show_detail` can be true) and the lead gap (`lead_gap_rows`: the
    // SectionHeading breathing gap, the only one left); every
    // other row is exactly one line. `compose_row_lines` is the source of truth
    // for that rule — a debug assertion in `build_sidebar` keeps them lockstep.
    let heights: Vec<usize> = visible
        .iter()
        .enumerate()
        .map(|(i, row)| {
            if rail {
                return 1;
            }
            let mut h = 1;
            if row.kind.is_worktree()
                && model
                    .sidebar_display
                    .show_detail(detail_focused, i == detail_cursor)
                && crate::sidebar_detail::detail_has_content(row, &model.sidebar_display, {
                    let wt = row
                        .worktree_path
                        .as_deref()
                        .and_then(|p| model.sidebar_window_titles.get(p))
                        .map(String::as_str);
                    crate::sidebar_detail::title_echo(
                        row,
                        &model.sidebar_display,
                        &row_title(wt, row),
                    )
                })
            {
                h = 2;
            }
            h += lead_gap_rows(model, visible, i);
            h
        })
        .collect();

    SidebarGeom {
        heights,
        list_y,
        list_rows,
        cursor,
        detail_focused,
        detail_cursor,
        metrics,
    }
}

/// The quick-jump digit each visible row advertises, in `visible` order.
///
/// Digits are revealed only while the sidebar is focused — they declutter the
/// resting view but let you see the `Ctrl+N` (workspace) and `Alt+N` (worktree)
/// targets when you're navigating it. Each axis counts independently in visible
/// order, slots 1..=9, matching the dispatch: workspaces follow
/// `sidebar_workspace_order` (switchable = has a `worktree_path`); worktrees
/// follow `sidebar_worktree_order` (Tab targets).
///
/// Two suppressions on top of that, both **one-directional** — a digit is only
/// ever hidden when we can prove it does not work. Neither shifts the numbering
/// (dispatch is unchanged: `Alt+3` still means worktree 3), and the painters
/// reserve the 3-column gutter for a `None` slot either way, so nothing moves:
///
/// - **Workspace (`Ctrl`) digits** vanish entirely when
///   [`FrameModel::ctrl_digits_reportable`] is `Some(false)` — the outer
///   terminal answered the startup probe and said it cannot report
///   `Ctrl+<digit>` distinctly, so those chords are undeliverable (worse:
///   `Ctrl+2` arrives as `Ctrl+Space` and opens the palette, `Ctrl+3` as
///   Escape). `Some(true)` and `None` (unknown) both keep every digit.
/// - **Worktree (`Alt`) digits claimed by the app-tab switcher** are not
///   advertised. `Alt+1..N` is intercepted before the keymap to switch app
///   tabs whenever there is more than one (`run.rs`'s app-tab block), so for
///   `N = model.app_tabs.len()` the first `N` worktree hints were a lie. One
///   tab or none claims nothing.
///
/// See THE-70.
fn quick_jump_slots(
    model: &FrameModel,
    visible: &[&crate::sidebar::SidebarRow],
) -> Vec<Option<u8>> {
    use crate::sidebar::RowKind;
    if !model.sidebar_focused {
        return vec![None; visible.len()];
    }
    let workspace_digits = model.ctrl_digits_reportable != Some(false);
    // The app-tab switcher only intercepts when there is more than one tab, and
    // `tab_target` returns `None` past the end — so exactly `len()` digits are
    // claimed, and an empty/single strip (including the very first frame, before
    // `app_tabs` is stamped) correctly claims nothing.
    let claimed_by_app_tabs = if model.app_tabs.len() > 1 {
        model.app_tabs.len()
    } else {
        0
    };
    let (mut ws, mut wt): (u8, u8) = (1, 1);
    visible
        .iter()
        .map(|r| match r.kind {
            RowKind::Workspace if r.worktree_path.is_some() => {
                let s = (workspace_digits && ws <= 9).then_some(ws);
                ws += 1;
                s
            }
            RowKind::Worktree | RowKind::PipelineWorktree
                if matches!(r.tab_target, Some(crate::sidebar::RowTarget::Tab(..))) =>
            {
                let s = (wt <= 9 && (wt as usize) > claimed_by_app_tabs).then_some(wt);
                wt += 1;
                s
            }
            _ => None,
        })
        .collect()
}

/// Lay out the sidebar rows for `rect` with the window top at `desired_scroll`
/// (clamped to the end of the list, never moved to chase the cursor — see
/// [`scroll_to_reveal`]). Variable row heights (the focused detail tier, the
/// section-heading gap) are resolved via [`sidebar_geom`] so render and click
/// share one source.
pub(crate) fn build_sidebar(model: &FrameModel, rect: Rect, desired_scroll: usize) -> SidebarFrame {
    use crate::sidebar::RowKind;
    let rail = model.sidebar_rail;
    let visible: Vec<&crate::sidebar::SidebarRow> =
        model.sidebar_rows.iter().filter(|r| r.visible).collect();

    let slots = quick_jump_slots(model, &visible);
    // Whole-list parity, not window-local: the paint below starts at `scroll`,
    // and a window-local count would flip a block's tint as the list scrolled.
    let parity = block_parity(&visible);
    // Ancestor guide bits, once over the whole visible list (not the window),
    // so a guide never breaks where the scroll window starts. Section-opening
    // headers (folder, Other, Pipelines, project) scan as depth 0: they keep
    // their own layout and interrupt the line, so no pipe dangles into them.
    let guide_depths: Vec<u8> = visible
        .iter()
        .map(|r| match r.kind {
            RowKind::Worktree
            | RowKind::BatchGroup
            | RowKind::ShowMore
            | RowKind::Terminal
            | RowKind::PipelineWorktree
            | RowKind::EmptyHint => r.depth,
            _ => 0,
        })
        .collect();
    let guides = ancestor_guides(&guide_depths);

    let geom = sidebar_geom_from(model, rect, &visible);
    let SidebarGeom {
        ref heights,
        list_y,
        list_rows,
        cursor,
        detail_focused,
        detail_cursor,
        metrics,
    } = geom;

    // Purely geometric: the window may sit anywhere from the top to the end of
    // the list. Revealing the cursor is the STATE layer's job
    // (`handlers::sidebar_scroll`) — putting it here would make paint depend on
    // a policy the hit-test could disagree with. When the list fits,
    // `max_sidebar_scroll` is 0, so this pins to 0 and the frame is identical
    // to a pre-scroll-model one.
    let scroll = desired_scroll.min(max_sidebar_scroll(heights, list_rows));

    // Reserve the scrollbar column before composing right-aligned workspace
    // tokens. The paint rect and the hit geometry must use the same content
    // width, or an overflow gutter could clip a token while leaving its hit
    // span active in the gutter.
    let window = sidebar_window(heights, list_rows, scroll);
    let reserve_scrollbar = !rail
        && list_rows > 0
        && rect.cols > SIDEBAR_OVERFLOW_COLS
        && window.total_cells > list_rows;
    let content_cols = rect.cols - usize::from(reserve_scrollbar);

    // The warm-pool chip rides the ACTIVE workspace's row — the workspace_slug of
    // the active worktree row. (Workspace rows themselves carry `active = false`.)
    let active_ws_slug: Option<String> = visible
        .iter()
        .find(|r| r.active && r.kind.is_worktree())
        .map(|r| r.workspace_slug.clone());

    // Compose ONLY the rows that land inside the list window.
    let mut rows = Vec::new();
    let mut y = list_y;
    let bottom = list_y + list_rows;
    for (i, row) in visible.iter().enumerate().skip(scroll) {
        if y >= bottom {
            break;
        }
        let is_cursor = i == cursor;
        // A row is the last child at its depth when the next visible row steps
        // back up the tree (or there is none) — drives the └ vs ├ connector.
        let is_last = visible.get(i + 1).is_none_or(|n| n.depth < row.depth);
        let pool = if row.kind == RowKind::Workspace
            && active_ws_slug.as_deref() == Some(row.workspace_slug.as_str())
        {
            model.pool
        } else {
            None
        };
        let mut mq_geometry = None;
        let mut lines = if rail {
            vec![compose_rail_line(row)]
        } else {
            let wt = row
                .worktree_path
                .as_deref()
                .and_then(|p| model.sidebar_window_titles.get(p))
                .map(String::as_str);
            let show_detail = model
                .sidebar_display
                .show_detail(detail_focused, i == detail_cursor);
            compose_row_lines(
                row,
                wt,
                model.preview.as_ref().filter(|_| row.active),
                is_cursor,
                show_detail,
                is_last,
                slots[i],
                pool,
                content_cols,
                &mut mq_geometry,
                &model.sidebar_display,
                guides[i],
            )
        };
        // The lead gap — a section banner's breathing space — comes from
        // `lead_gap_rows`, the same source the height pass reads, so the
        // lockstep assertion below holds by construction.
        let lead_gap = lead_gap_rows(model, &visible, i);
        for _ in 0..lead_gap {
            lines.insert(0, crate::seg::Line::Blank);
        }
        debug_assert_eq!(
            lines.len().max(1),
            heights[i],
            "height pass diverged from compose_row_lines for row {i} ({:?})",
            row.kind
        );
        let bg = row_bg(row, i, cursor, parity[i], model);
        // The cursor row always carries the left-edge bar; focus only tints it.
        let cursor_bar = !rail && is_cursor && !matches!(row.kind, RowKind::SectionHeading);
        let height = heights[i].min(bottom - y); // clip a partly-fitting tail row
        // `draw_lines` keeps a clipped row's FIRST `height` lines, which is
        // right for a worktree (name before detail) and wrong for a gapped row
        // (a section heading), whose line 0 is the blank —
        // the banner/label is what got dropped, so the row painted as an
        // invisible blank that still ate a screen row. Trim the gap instead.
        // Strictly AFTER the lockstep assertion above, which must keep seeing
        // the untrimmed vector.
        if height < lines.len() && lead_gap > 0 {
            lines.remove(0);
        }
        // What paint and hit-testing must treat as the gap: the LEADING blanks
        // actually still in `lines`. The trim above may have removed it, and
        // both consumers must then see a gap-less row (the caret sits on the
        // label line again).
        let lead_gap = lines
            .iter()
            .take_while(|l| matches!(l, crate::seg::Line::Blank))
            .count();
        let mq_span = if !rail && row.kind == RowKind::Workspace {
            mq_geometry.map(|(mq_width, right_width)| {
                let start = rect.x + content_cols.saturating_sub(right_width);
                (start, start + mq_width)
            })
        } else {
            None
        };
        rows.push(SidebarPlacement {
            visible_index: i,
            y,
            height,
            lead_gap,
            lines,
            bg,
            cursor_bar,
            mq_span,
        });
        y += heights[i];
    }
    // Navigation-hints footer: revealed only while the sidebar is focused (the
    // same "reveal on focus" language as the Alt/Ctrl+N digit hints), and only
    // when the laid-out list leaves genuine blank space below it. Anchoring to
    // the tail means it fills the empty column bottom without ever pushing a row
    // or forcing a scroll — a full list simply shows no hints. It sits just
    // above the metrics section (the list `bottom`).
    let hints = if rail || !model.sidebar_focused {
        None
    } else {
        // Adaptive: show as many tips as the blank tail affords, rather than
        // all-or-nothing. The list is ordered most-discoverable-first, so
        // clipping the tail degrades gracefully — and growing the key table
        // can never make the whole footer vanish.
        let blank = bottom.saturating_sub(y);
        // 1 row for the rule/title + 1 row of gap above it.
        let max_tips = blank.saturating_sub(2);
        (max_tips >= MIN_SIDEBAR_HINT_ROWS).then(|| {
            let tips = max_tips.min(model.sidebar_hints.len());
            let hint_h = tips + 1;
            Rect {
                x: rect.x,
                y: bottom - hint_h,
                cols: rect.cols,
                rows: hint_h,
            }
        })
    };
    // What this pass could and could not show. Measured from the same heights
    // the loop walked, so the two can never disagree.
    // The overflow affordances. Both are pure overlays derived AFTER layout:
    // reserving budget for them would shrink `list_rows`, which is exactly the
    // shortage they exist to report. Suppressed in the rail (4 columns) and
    // whenever the column is too narrow to say anything useful.
    //
    // The gutter is reserved ONLY when the list actually overflows, so a list
    // that fits renders byte-identically to a pre-scroll-model frame.
    let room = !rail && list_rows > 0 && rect.cols > SIDEBAR_OVERFLOW_COLS;
    let scrollbar = (room && window.total_cells > list_rows).then(|| {
        let thumb_rows = ((list_rows * list_rows) / window.total_cells)
            .max(1)
            .min(list_rows);
        // Distribute the thumb across the track in proportion to how much
        // content is above the window. `span` is 0-safe: the `then` guard
        // already established `total_cells > list_rows`.
        let span = window.total_cells - list_rows;
        let thumb_y = list_y + (window.above_cells * (list_rows - thumb_rows)) / span;
        Scrollbar {
            x: rect.x + rect.cols - 1,
            y: list_y,
            rows: list_rows,
            thumb_y: thumb_y.min(bottom - thumb_rows),
            thumb_rows,
        }
    });
    // Chips live INSIDE the content columns, so they can never overpaint the
    // gutter (which is drawn first).
    let content_cols = rect.cols - usize::from(scrollbar.is_some());
    let chip = |at_y: usize, hidden: usize| {
        (room && hidden > 0 && content_cols >= SIDEBAR_OVERFLOW_COLS).then(|| OverflowChip {
            rect: Rect {
                x: rect.x + content_cols - SIDEBAR_OVERFLOW_COLS,
                y: at_y,
                cols: SIDEBAR_OVERFLOW_COLS,
                rows: 1,
            },
            hidden,
        })
    };
    let overflow_above = chip(list_y, window.hidden_above);
    let overflow_below = chip(bottom.saturating_sub(1), window.hidden_below);

    SidebarFrame {
        rows,
        scroll,
        metrics,
        hints,
        window,
        content_cols,
        scrollbar,
        overflow_above,
        overflow_below,
    }
}

/// Paint the scroll affordances: the right-edge proportional gutter, and the
/// `⌄N` / `^N` count chips marking rows the window could not show.
///
/// Both are overlays — they take no layout budget and are absent from
/// `frame.rows`, so hit-testing never sees them (a click on either resolves to
/// the row beside it). A chip rides the underlying row's background so it reads
/// as an overlay rather than a notch punched in the cursor or active row.
fn draw_sidebar_overflow(surface: &mut Surface, frame: &SidebarFrame, model: &FrameModel) {
    if let Some(bar) = frame.scrollbar {
        let glyph = crate::caps::active_glyphs().half_block_r;
        let thumb_fg = if model.sidebar_focused {
            col(S::Focus)
        } else {
            col(S::Dim)
        };
        for dy in 0..bar.rows {
            let y = bar.y + dy;
            let on_thumb = y >= bar.thumb_y && y < bar.thumb_y + bar.thumb_rows;
            let fg = if on_thumb { thumb_fg } else { col(S::Ghost2) };
            draw_text(surface, bar.x, y, glyph, fg, col(S::Panel), 1);
        }
    }

    let g = crate::caps::active_glyphs();
    for (chip, glyph) in [
        (frame.overflow_above, g.arrow_up),
        (frame.overflow_below, g.arrow_down),
    ] {
        let Some(c) = chip else { continue };
        // Ride the row under the chip so it doesn't punch a hole in a
        // highlighted row; fall back to the panel tint on a blank tail.
        let bg = frame
            .rows
            .iter()
            .find(|p| c.rect.y >= p.y && c.rect.y < p.y + p.height)
            .map(|p| tok_col(p.bg))
            .unwrap_or_else(|| col(S::Panel));
        // Right-aligned in the 4-col chip: a leading gap keeps it off the row's
        // own text, and `{:>2}` keeps 1- and 2-digit counts in one column.
        let label = format!(" {glyph}{:>2}", c.hidden.min(99));
        draw_text(
            surface,
            c.rect.x,
            c.rect.y,
            &label,
            col(S::Faint),
            bg,
            c.rect.cols,
        );
    }
}

/// Don't bother with a NAVIGATE footer that can't show at least this many tips
/// — a one- or two-row stub reads as clutter rather than help.
const MIN_SIDEBAR_HINT_ROWS: usize = 3;

/// Width of an overflow chip: a direction glyph plus up to two digits (` ⌄12`).
const SIDEBAR_OVERFLOW_COLS: usize = 4;

/// Paint the navigation-hints footer: a rule + " NAVIGATE " title (matching the
/// metrics section) over a column of dim chord / label pairs.
///
/// `tips` comes from `model.sidebar_hints`
/// ([`crate::sidebar_keytable::footer_hints`]) — registry-derived jump chords
/// plus the sidebar key table — so nothing here is a hard-coded key.
fn draw_sidebar_hints(surface: &mut Surface, rect: Rect, tips: &[(String, String)]) {
    if rect.rows < 2 || rect.cols == 0 {
        return;
    }
    let line = crate::caps::active_glyphs().box_h.repeat(rect.cols);
    draw_text(
        surface,
        rect.x,
        rect.y,
        &line,
        col(S::Border),
        col(S::Panel),
        rect.cols,
    );
    draw_text_bold(
        surface,
        rect.x + 1,
        rect.y,
        " NAVIGATE ",
        col(S::Dim),
        col(S::Panel),
        rect.cols.saturating_sub(1),
    );

    // Only the tips that actually fit contribute to the label column width, so
    // a clipped-off wide chord can't leave the visible rows over-indented.
    let tips = &tips[..tips.len().min(rect.rows.saturating_sub(1))];
    let chord_w = tips
        .iter()
        .map(|(c, _)| unicode_width::UnicodeWidthStr::width(c.as_str()))
        .max()
        .unwrap_or(0);
    let max_y = rect.y + rect.rows;
    let right = rect.x + rect.cols;
    for (i, (chord, label)) in tips.iter().enumerate() {
        let y = rect.y + 1 + i;
        if y >= max_y {
            break;
        }
        draw_text(
            surface,
            rect.x + 1,
            y,
            chord,
            col(S::Faint),
            col(S::Panel),
            rect.cols.saturating_sub(1),
        );
        let lx = rect.x + 1 + chord_w + 1;
        if lx < right {
            draw_text(
                surface,
                lx,
                y,
                label,
                col(S::Ghost),
                col(S::Panel),
                right - lx,
            );
        }
    }
}

/// The largest *useful* top-row index: the smallest `s` whose remaining tail
/// `heights[s..]` fits entirely inside `list_rows` — i.e. "scrolled to the
/// end". `0` when the whole list already fits. Scrolling past this only
/// reveals blank space; leaving it UNBOUNDED is what used to strand the last
/// rows off the bottom with no way to reach them.
///
/// Never returns `>= heights.len()`, so a single row taller than the whole
/// window still yields a valid top index.
pub(crate) fn max_sidebar_scroll(heights: &[usize], list_rows: usize) -> usize {
    let n = heights.len();
    if n == 0 {
        return 0;
    }
    let mut used = 0usize;
    for (i, h) in heights.iter().enumerate().rev() {
        used += h;
        if used > list_rows {
            // Row `i` no longer fits, so `i + 1` is the last offset whose tail
            // does. Cap at `n - 1`: a lone over-tall row is still a valid top.
            return (i + 1).min(n - 1);
        }
    }
    0
}

/// Move `desired` the MINIMUM distance that brings `cursor` fully into view —
/// up if the cursor sits above the window, down if its last line falls past the
/// bottom — never past [`max_sidebar_scroll`].
///
/// This is the *reveal policy*, and it deliberately does NOT live inside
/// [`build_sidebar`]: paint and hit-test share that function, so it must stay a
/// pure geometric mapping of `desired_scroll`. Cursor-follow belongs to the
/// state layer (`handlers::sidebar_scroll`), which calls this and writes the
/// result back onto `SidebarState::scroll`.
///
/// O(n·window), and `n` is the worktree count — tiny.
pub(crate) fn scroll_to_reveal(
    heights: &[usize],
    cursor: usize,
    list_rows: usize,
    desired: usize,
) -> usize {
    let n = heights.len();
    if n == 0 || list_rows == 0 {
        return 0;
    }
    let cursor = cursor.min(n - 1);
    // Start from the caller's window, bounded by the end of the list, then walk
    // it the shortest distance that reveals the cursor. Clamping to `cursor`
    // first handles "the cursor is above the window" in one step.
    let mut scroll = desired
        .min(max_sidebar_scroll(heights, list_rows))
        .min(cursor);
    loop {
        // Walk from `scroll`; does the cursor row's last line fit in the window?
        let mut used = 0usize;
        let mut fits = false;
        for (i, h) in heights.iter().enumerate().skip(scroll) {
            if i == cursor {
                fits = used + h <= list_rows;
                break;
            }
            used += h;
            if used >= list_rows {
                break;
            }
        }
        if fits || scroll >= cursor {
            break;
        }
        scroll += 1;
    }
    scroll
}

/// Where the list window sits for a given `scroll`, and how much content falls
/// outside it. The scroll affordances and the event loop's scroll math read
/// this; it composes nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SidebarWindow {
    /// The offset this window was measured at (already clamped).
    pub scroll: usize,
    /// First visible-row index laid out (== `scroll` when non-empty).
    pub first_visible: usize,
    /// Last visible-row index with at least one line laid out. Equal to
    /// `first_visible` for an empty/degenerate window.
    pub last_visible: usize,
    /// Rows scrolled off the top.
    pub hidden_above: usize,
    /// Rows that got no line at all. A partially-clipped tail row counts as
    /// SHOWN, not hidden — it is on screen, so counting it would make the
    /// "N more" chip lie.
    pub hidden_below: usize,
    /// Cells of content above the window — drives the scrollbar thumb.
    pub above_cells: usize,
    /// Total cells the whole list would occupy.
    pub total_cells: usize,
    pub list_rows: usize,
}

/// Measure the window `heights`/`list_rows`/`scroll` produce. Mirrors the
/// compose loop in [`build_sidebar`] exactly (`break` once `y >= bottom`), so
/// the two can never disagree about what is on screen.
pub(crate) fn sidebar_window(heights: &[usize], list_rows: usize, scroll: usize) -> SidebarWindow {
    let n = heights.len();
    let total_cells: usize = heights.iter().sum();
    let scroll = scroll.min(n.saturating_sub(1));
    let above_cells: usize = heights.iter().take(scroll).sum();
    let mut w = SidebarWindow {
        scroll,
        first_visible: scroll,
        last_visible: scroll,
        hidden_above: scroll,
        hidden_below: 0,
        above_cells,
        total_cells,
        list_rows,
    };
    if n == 0 || list_rows == 0 {
        w.hidden_below = n.saturating_sub(scroll);
        return w;
    }
    let mut y = 0usize;
    let mut laid_end = scroll;
    for (i, h) in heights.iter().enumerate().skip(scroll) {
        if y >= list_rows {
            break;
        }
        laid_end = i + 1;
        y += h;
    }
    w.last_visible = laid_end.saturating_sub(1).max(scroll);
    w.hidden_below = n - laid_end;
    w
}

/// Background token for a row: cursor selection > active worktree > multi-select
/// mark > the recessed band for the project tier (workspace/host headers) > the
/// block tint. Folders deliberately fall through to the block tint — the band is
/// what says "a repo starts here" (THE-64). Section banners never highlight —
/// they read as titles.
///
/// `alt` is the row's project-block parity from [`block_parity`]: alternate
/// blocks take [`S::PanelAlt`] instead of [`S::Panel`], which is what separates
/// two abutting repos now that the blank divider row is gone. The header band
/// stays [`S::Bg0`] on BOTH parities — `panel_alt` is derived only 35% of the
/// way from `panel` to `bg0` precisely so a header is still the darkest row in
/// an alt-tinted block.
fn row_bg(
    row: &crate::sidebar::SidebarRow,
    i: usize,
    cursor: usize,
    alt: bool,
    model: &FrameModel,
) -> crate::seg::Tok {
    use crate::seg::Tok;
    use crate::sidebar::RowKind;
    // Live drag: the source row lifts; a file-into target highlights.
    if let Some(drag) = &model.sidebar_drag {
        if drag.source == Some(i) {
            return Tok::Slot(S::Raise);
        }
        if drag.spot == DragSpotViz::Target(i) {
            return Tok::SelAccent;
        }
    }
    if row.kind == RowKind::SectionHeading {
        return Tok::Slot(S::Panel);
    }
    let header = matches!(row.kind, RowKind::Workspace | RowKind::TerminalHost);
    if i == cursor {
        Tok::Slot(S::Panel2)
    } else if row.active && row.kind != RowKind::BatchGroup {
        // A batch header's `active` only means "holds the active worktree"
        // (its label goes Focus); the member row carries the tint.
        Tok::SelAccent
    } else if model.sidebar_marked.contains(&i) {
        Tok::Slot(S::Raise)
    } else if header {
        Tok::Slot(S::Bg0)
    } else if alt && tint_on(model) {
        Tok::Slot(S::PanelAlt)
    } else {
        Tok::Slot(S::Panel)
    }
}

/// Resolve a seg color token to a concrete color (for the focus bar's bg).
fn tok_col(t: crate::seg::Tok) -> ColorAttribute {
    with_palette(|p| t.resolve(p))
}

/// One rendered row for the mouse path: on-screen geometry plus the identity
/// and affordances hit-testing needs (kind, stable key, the caret cell).
/// Derived from the same `build_sidebar` pass as the paint, so it can never
/// drift from pixels.
#[derive(Debug, Clone)]
pub(crate) struct RowHit {
    pub visible_index: usize,
    pub y: usize,
    pub height: usize,
    pub kind: crate::sidebar::RowKind,
    pub pin_key: String,
    /// The x of the collapse caret cell, for collapsible rows: clicking it
    /// toggles collapse instead of activating.
    pub caret_x: Option<usize>,
    /// Blank rows at the head of this hit box (the banner's breathing gap).
    /// The caret cell only counts on the label lines below them — nothing is
    /// under a blank line, so a gap click must not toggle collapse.
    pub lead_gap: usize,
    /// The exact painted merge-queue token span, when present.
    pub mq_span: Option<(usize, usize)>,
}

/// The rendered rows resolved for mouse hit-testing (see [`RowHit`]).
pub(crate) fn hit_rows(model: &FrameModel, rect: Rect) -> Vec<RowHit> {
    use crate::sidebar::RowKind;
    let frame = build_sidebar(model, rect, model.sidebar_scroll);
    let visible: Vec<&crate::sidebar::SidebarRow> =
        model.sidebar_rows.iter().filter(|r| r.visible).collect();
    frame
        .rows
        .iter()
        .filter_map(|p| {
            let row = visible.get(p.visible_index)?;
            // The caret geometry below is the FULL layout's; the rail paints
            // no caret at all (`compose_rail_line`), so advertising one there
            // made unmarked cells toggle collapse (and the focused offset even
            // landed outside the 4-column rail).
            let caret_x = match row.kind {
                _ if model.sidebar_rail => None,
                // Header rows always reserve the 3-col quick-jump gutter
                // (`compose_row_lines` mirrors this), so the caret sits at a
                // stable column regardless of focus.
                RowKind::Workspace | RowKind::TerminalHost => Some(rect.x + 4),
                RowKind::Folder | RowKind::PipelineGroup | RowKind::OtherGroup => Some(rect.x + 3),
                // A lane sits one level in from its group's caret.
                RowKind::PipelineLane => Some(rect.x + 5),
                // Gutter (4) + the tree lead at the batch row's depth.
                RowKind::BatchGroup => {
                    Some(rect.x + 6 + 2 * (row.depth.saturating_sub(1) as usize))
                }
                _ => None,
            };
            Some(RowHit {
                visible_index: p.visible_index,
                y: p.y,
                height: p.height,
                kind: row.kind,
                pin_key: row.pin_key.clone(),
                caret_x,
                lead_gap: p.lead_gap,
                mq_span: p.mq_span,
            })
        })
        .collect()
}

/// The rendered row under screen row `my`, if any.
pub(crate) fn row_at(hits: &[RowHit], my: usize) -> Option<&RowHit> {
    hits.iter().find(|h| my >= h.y && my < h.y + h.height)
}

/// The rendered row nearest screen row `my`: the row under it when there is
/// one, else the FIRST row when `my` is above them all and the LAST when it is
/// below.
///
/// For DRAG samples only — a click on blank space must not select a row, so
/// `on_left_press` / `on_right_press` keep the strict [`row_at`]. The drag path
/// clamps because the blank tail below the last row (and the gap above the
/// first) is inside the sidebar's own rect and looks like part of the list;
/// resolving it to nothing made a release there silently do nothing.
///
/// `hits` is built from [`SidebarFrame::rows`] in paint order, so it is sorted
/// by `y` and the two ends are `first()` / `last()` rather than a min/max scan.
/// An empty slice has no nearest row: `None`.
pub(crate) fn row_at_clamped(hits: &[RowHit], my: usize) -> Option<&RowHit> {
    if let Some(hit) = row_at(hits, my) {
        return Some(hit);
    }
    let first = hits.first()?;
    if my < first.y {
        Some(first)
    } else {
        hits.last()
    }
}

/// Live drag feedback carried on the model: the renderer lifts the source row
/// and paints the drop affordance. Loop-transient (mouse press → release);
/// never part of hydration equality.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarDragViz {
    /// Visible-row index of the row being dragged (renders raised), or `None`
    /// when it has scrolled out of the window. `Option` rather than a sentinel:
    /// this used to carry `usize::MAX` for "off-screen", which is a real index
    /// as far as every comparison is concerned.
    pub source: Option<usize>,
    pub spot: DragSpotViz,
}

/// Row heights frozen for the duration of a sidebar drag gesture.
///
/// A worktree row is 1 or 2 lines depending on the detail tier
/// ([`SidebarDisplay::show_detail`]), and that tier depends on sidebar focus and
/// the cursor row — both of which move during a press-drag: the press hands
/// focus to the sidebar (under the default `FocusDetail::All` every
/// branch-bearing row grows), activating a row can hand focus straight back to
/// the center pane (every row shrinks), and edge autoscroll keeps moving the
/// cursor. Rows reflowing under a held pointer silently change the drop target
/// with no pointer motion at all.
///
/// The lock carries the values the **pressed frame was painted with**, so
/// nothing reflows mid-gesture — and a press that turns out to be a plain click
/// paints identically to the frame before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarLayoutLock {
    pub detail_focused: bool,
    pub detail_cursor: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DragSpotViz {
    /// Insert before this visible row: an accent rule paints above it.
    InsertBefore(usize),
    /// Insert at the end of the sibling run that ends after this visible row:
    /// the rule paints below it.
    InsertAfter(usize),
    /// Drop files the source into this row (folder / workspace header):
    /// the target row highlights.
    Target(usize),
    /// No valid drop here; only the source lift renders.
    Invalid,
}

fn draw_metrics_section(surface: &mut Surface, rect: Rect, model: &FrameModel) {
    if rect.rows < 2 || rect.cols == 0 {
        return;
    }

    let line = crate::caps::active_glyphs().box_h.repeat(rect.cols);
    draw_text(
        surface,
        rect.x,
        rect.y,
        &line,
        col(S::Border),
        col(S::Panel),
        rect.cols,
    );
    draw_text_bold(
        surface,
        rect.x + 1,
        rect.y,
        " METRICS ",
        col(S::Text),
        col(S::Panel),
        rect.cols.saturating_sub(1),
    );

    let mut y = rect.y + 1;
    let max_y = rect.y + rect.rows;
    for target in &model.metrics.targets {
        if y >= max_y {
            break;
        }
        let gl = crate::caps::active_glyphs();
        let (dot, dot_fg, health) = match target.health {
            crate::metrics::MetricHealth::Up => (gl.dot_filled, theme_color(theme::GREEN), "up"),
            crate::metrics::MetricHealth::Stale => (gl.dot_hollow, col(S::Dim), "stale"),
            crate::metrics::MetricHealth::Error => (gl.dot_hollow, theme_color(theme::RED), "err"),
        };
        draw_text(surface, rect.x + 1, y, dot, dot_fg, col(S::Panel), 1);
        let label = format!("{} {}", target.name, health);
        draw_text(
            surface,
            rect.x + 3,
            y,
            &label,
            col(S::Text),
            col(S::Panel),
            rect.cols.saturating_sub(3),
        );
        y += 1;

        match target.health {
            crate::metrics::MetricHealth::Up => {
                for sample in target.samples.iter().take(3) {
                    if y >= max_y {
                        break;
                    }
                    let value = crate::metrics::format_sample_value(sample.value);
                    let line = format!("  {} {}", sample.name, value);
                    draw_text(
                        surface,
                        rect.x + 1,
                        y,
                        &line,
                        col(S::Dim),
                        col(S::Panel),
                        rect.cols.saturating_sub(1),
                    );
                    y += 1;
                }
            }
            crate::metrics::MetricHealth::Stale | crate::metrics::MetricHealth::Error => {
                if y < max_y {
                    let err = target.error.as_deref().unwrap_or("scrape failed");
                    let line = format!("  err: {err}");
                    draw_text(
                        surface,
                        rect.x + 1,
                        y,
                        &line,
                        col(S::Faint),
                        col(S::Panel),
                        rect.cols.saturating_sub(1),
                    );
                    y += 1;
                }
            }
        }
    }
}

/// Per visible row, bit k-1 set = a later row at depth k follows before the tree steps above k.
///
/// One reverse scan: `seen[k-1]` records "a row at depth k lies ahead and
/// nothing shallower than k sits between it and here". A row at depth `d`
/// clears every deeper level (it steps the tree above them) and marks its
/// own; depth 0 (a project header) resets all of them. Depths past 8 have no
/// bit and only clear.
fn ancestor_guides(depths: &[u8]) -> Vec<u8> {
    let mut seen = [false; 8];
    let mut out = vec![0u8; depths.len()];
    for (i, &d) in depths.iter().enumerate().rev() {
        out[i] = seen
            .iter()
            .enumerate()
            .fold(0u8, |acc, (k, &s)| if s { acc | (1 << k) } else { acc });
        let d = usize::from(d);
        // Levels deeper than `d` (index >= d) are stepped above here.
        for s in seen.iter_mut().skip(d) {
            *s = false;
        }
        if (1..=8).contains(&d) {
            seen[d - 1] = true;
        }
    }
    out
}

/// The ancestor indent of a tree row at `depth`: one 2-cell step per level
/// `k < depth`, carrying a ghost `tree_pipe` in its first cell when bit `k-1`
/// of `guides` is set (a later row at depth `k` still follows), else blank.
/// Always `(depth-1)*2` cells wide.
fn guide_indent(depth: u8, guides: u8) -> Vec<crate::seg::Seg> {
    use crate::seg::{Tok, seg, sp};
    let gl = crate::caps::active_glyphs();
    let levels = usize::from(depth.saturating_sub(1));
    let mut out = Vec::new();
    let mut blank = 0usize;
    for k in 1..=levels {
        if k <= 8 && guides & (1 << (k - 1)) != 0 {
            if blank > 0 {
                out.push(sp(blank));
            }
            out.push(seg(Tok::Slot(S::Ghost2), gl.tree_pipe));
            blank = 1;
        } else {
            blank += 2;
        }
    }
    // With no pipe this is the single `sp((depth-1)*2)` it always was.
    if out.is_empty() || blank > 0 {
        out.push(sp(blank));
    }
    out
}

/// The indent + connector segments for a tree row at `depth` (worktree = 1,
/// folder child = 2). Two cells of indent per ancestor level (ancestor guides
/// per [`ancestor_guides`]), then a `└`/`├` connector in a ghost tone so the
/// nesting is visible at a glance.
fn tree_lead(depth: u8, is_last: bool, guides: u8) -> Vec<crate::seg::Seg> {
    use crate::seg::{Tok, seg};
    let gl = crate::caps::active_glyphs();
    let conn = if is_last { gl.tree_corner } else { gl.tree_tee }; // └ / ├
    let mut out = guide_indent(depth, guides);
    out.push(seg(Tok::Slot(S::Ghost2), format!("{conn} ")));
    out
}

/// The lead of a worktree row's detail line: the same indent as the first
/// line (ancestor guides included), with a ghost tree pipe under the row's own
/// tee connector (blank under a corner). Returns the segments and their
/// display width (`4 + (depth-1)*2 + 4`).
fn detail_tree_lead(depth: u8, is_last: bool, guides: u8) -> (Vec<crate::seg::Seg>, usize) {
    use crate::seg::{Tok, seg, sp};
    let gl = crate::caps::active_glyphs();
    let pad = 4 + (depth.saturating_sub(1) as usize) * 2;
    let guide = if is_last {
        "  ".to_string()
    } else {
        format!("{} ", gl.tree_pipe)
    };
    let indent = guide_indent(depth, guides);
    let mut lead = Vec::with_capacity(indent.len() + 3);
    if indent.len() == 1 {
        // No ancestor pipe: one pad segment, as before.
        lead.push(sp(pad));
    } else {
        lead.push(sp(4));
        lead.extend(indent);
    }
    lead.push(seg(Tok::Slot(S::Ghost2), guide));
    lead.push(sp(2));
    (lead, pad + 4)
}

/// Returns whether this row should be emphasized and the short explanation.
fn emphasis_reason(
    row: &crate::sidebar::SidebarRow,
    mode: thegn_core::config::SidebarEmphasis,
) -> Option<&'static str> {
    use crate::sidebar::ActivityState;
    use thegn_core::attention::{AttentionReason as R, AttentionTier as T};
    use thegn_core::config::SidebarEmphasis as M;
    if row.folder_gone || row.active {
        return None;
    }
    let score = row.attention;
    match mode {
        M::Off => None,
        M::Ready => {
            let reason = score.map(|s| s.reason);
            if row.activity == ActivityState::Waiting && row.has_agent {
                Some(if reason == Some(R::AgentNeedsInput) {
                    "needs input"
                } else {
                    "agent ready"
                })
            } else {
                match reason {
                    Some(R::AgentNeedsInput) if row.activity != ActivityState::Read => {
                        Some("needs input")
                    }
                    Some(R::AgentDone)
                        if row.has_agent
                            && !matches!(
                                row.activity,
                                ActivityState::Active | ActivityState::Read
                            ) =>
                    {
                        Some("agent ready")
                    }
                    _ => None,
                }
            }
        }
        M::Attention => {
            if row.activity == ActivityState::Failed {
                Some("bring-up failed")
            } else {
                score.and_then(|s| match s.tier {
                    T::Blocked => Some(s.reason.label()),
                    _ => None,
                })
            }
        }
        M::Activity => match row.activity {
            ActivityState::Active | ActivityState::Loading => Some("activity"),
            ActivityState::Waiting if row.has_agent => {
                if score.is_some_and(|s| s.reason == R::AgentNeedsInput) {
                    Some("needs input")
                } else {
                    Some("agent ready")
                }
            }
            ActivityState::Waiting => None,
            ActivityState::Failed => Some("bring-up failed"),
            ActivityState::Read => None,
            _ => score.and_then(|s| match s.tier {
                T::Blocked | T::Failure | T::Waiting
                    if !matches!(
                        s.reason,
                        R::GateError | R::AgentBlocked | R::QueueNeedsHuman
                    ) =>
                {
                    Some(s.reason.label())
                }
                _ => None,
            }),
        },
    }
}

/// The worktree name's tone and weight (the tone ladder): active remains Focus;
/// emphasis follows the configured signal; a seen or idle row is Dim.
fn name_tone(
    row: &crate::sidebar::SidebarRow,
    is_cursor: bool,
    mode: thegn_core::config::SidebarEmphasis,
) -> (crate::seg::Tok, bool) {
    use crate::seg::Tok;
    use crate::sidebar::ActivityState;
    if row.folder_gone {
        return (Tok::Slot(S::Ghost), false);
    }
    if row.active {
        return (Tok::Slot(S::Focus), false);
    }
    if emphasis_reason(row, mode).is_some() {
        return (Tok::Slot(S::Text), true);
    }
    match row.activity {
        ActivityState::Active | ActivityState::Loading | ActivityState::Waiting => {
            (Tok::Slot(S::Text), false)
        }
        _ if is_cursor => (Tok::Slot(S::Text), false),
        _ => (Tok::Slot(S::Dim), false),
    }
}

/// A batch member's on-screen name: `label` without the shared batch
/// `prefix`, but only when the label starts with it and something is left.
fn shown_name<'a>(label: &'a str, prefix: Option<&str>) -> &'a str {
    match prefix {
        Some(p) if !p.is_empty() => match label.strip_prefix(p) {
            Some(rest) if !rest.is_empty() => rest,
            _ => label,
        },
        _ => label,
    }
}

/// The right cluster of a batch row: `N need(s) you`, `N active`, `N done`,
/// joined by a ghost middot, keeping whole parts from the left (priority
/// order) while they fit in `avail` cells — a part is dropped, never clipped.
fn batch_right_cluster(
    stats: &crate::sidebar::fold::GroupStats,
    avail: usize,
) -> Vec<crate::seg::Seg> {
    use crate::seg::{Seg, Tok, seg, seg_width};
    let gl = crate::caps::active_glyphs();
    let mut parts: Vec<Seg> = Vec::new();
    if stats.blocked > 0 {
        let verb = if stats.blocked == 1 {
            "needs you"
        } else {
            "need you"
        };
        parts.push(
            seg(
                Tok::Slot(S::ActivityWaiting),
                format!("{} {verb}", stats.blocked),
            )
            .bold(),
        );
    }
    if stats.active > 0 {
        parts.push(seg(
            Tok::Slot(S::ActivityActive),
            format!("{} active", stats.active),
        ));
    }
    if stats.done > 0 {
        parts.push(seg(
            Tok::Slot(S::ActivityDone),
            format!("{} done", stats.done),
        ));
    }
    let mut out: Vec<Seg> = Vec::new();
    for part in parts {
        let sep = seg(Tok::Slot(S::Ghost), format!(" {} ", gl.middot));
        let extra = if out.is_empty() {
            crate::seg::cells(&part.text)
        } else {
            crate::seg::cells(&sep.text) + crate::seg::cells(&part.text)
        };
        if seg_width(&out) + extra > avail {
            break;
        }
        if !out.is_empty() {
            out.push(sep);
        }
        out.push(part);
    }
    out
}

/// The activity dot glyph (item 20): filled while active/waiting, hollow once
/// read-but-stuck, `↻` while building; `None` = nothing. ASCII-safe glyph set.
fn activity_dot_glyph(state: crate::sidebar::ActivityState) -> &'static str {
    use crate::sidebar::ActivityState::{Active, Failed, Loading, None, Read, Waiting};
    let g = crate::caps::active_glyphs();
    match state {
        Active | Waiting => g.dot_filled, // ● / *
        Read => g.dot_hollow,             // ○ / o
        Loading => g.refresh,             // ↻ / @ — worktree building
        Failed => g.cross,                // ✗ / x — env bring-up failed
        None => "",
    }
}

/// The activity dot color token per state (`activity_active` /
/// `activity_waiting` / `activity_done`; loading = accent).
///
/// `blocked` splits the two "awaiting you" states apart. The FSM only knows the
/// worktree went quiet after working; *why* you are needed comes from the
/// attention tier, which is fed by real evidence — an `agent_attention`
/// notification, a queue needing a human, a gate error. So a worktree whose most
/// urgent signal is [`thegn_core::attention::AttentionTier::Blocked`] keeps the
/// loud red dot ("it asked you something"), and a merely-finished one gets
/// calmer amber ("your turn").
/// Both used to be the same red, which made a finished turn shout as loudly as a
/// stuck one. Seen-vs-unread stays the filled/hollow glyph distinction.
fn activity_dot_tok(state: crate::sidebar::ActivityState, blocked: bool) -> crate::seg::Tok {
    use crate::sidebar::ActivityState::{Active, Failed, Loading, Read, Waiting};
    // Failed reads as an error, so it takes a red hue rather than an activity
    // slot; every other state maps to its activity/accent slot.
    match state {
        Failed => crate::seg::Tok::Hue(theme::Hue::Red),
        _ => crate::seg::Tok::Slot(match state {
            Active => S::ActivityActive,
            Waiting | Read if blocked => S::ActivityWaiting,
            Waiting | Read => S::ActivityDone,
            Loading => S::Accent,
            _ => S::Dim,
        }),
    }
}

/// Whether this row's most urgent signal is "something is blocked on you"
/// (an agent asked a question, a queue needs a human) rather than merely
/// "finished". Drives the red-vs-amber dot in [`activity_dot_tok`].
fn row_is_blocked(row: &crate::sidebar::SidebarRow) -> bool {
    row.attention
        .is_some_and(|a| a.tier == thegn_core::attention::AttentionTier::Blocked)
}

/// The short pipeline-stage tag beside the activity dot, e.g. `code·`.
///
/// The same shape as [`row_is_blocked`]: pure evidence off the row, consumed at
/// the draw site. Truncated hard — the tag is an orientation cue ("which stage
/// is this worktree's agent in"), never a label to read in full, and the
/// worktree name must keep the space.
fn stage_tag(row: &crate::sidebar::SidebarRow) -> Option<String> {
    use thegn_core::pipeline_report::display_cell;
    let s = row.pipeline_stage.as_deref()?.trim();
    if s.is_empty() {
        return None;
    }
    let short = display_cell(s)
        .chars()
        .take(STAGE_TAG_MAX)
        .collect::<String>();
    Some(format!("{short} "))
}

/// Widest stage tag the sidebar will paint.
const STAGE_TAG_MAX: usize = 6;
/// Preserve the workspace header's gutter, caret, and a short identity slice
/// before offering the optional right cluster any width.
const WORKSPACE_LABEL_FLOOR: usize = 10;

/// The workspace header's zone chip (empty when unzoned).
fn zone_chip(row: &crate::sidebar::SidebarRow) -> Vec<crate::seg::Seg> {
    use crate::seg::{Tok, seg, sp};
    use crate::sidebar::ZoneTag;
    match &row.zone {
        None => Vec::new(),
        Some(ZoneTag::Unknown) => vec![sp(1), seg(Tok::Slot(S::Faint), "zone ?")],
        Some(ZoneTag::Named { name, policy }) => {
            let name = thegn_core::pipeline_report::display_clip(name, 16);
            if *policy {
                vec![sp(1), seg(Tok::Slot(S::Ghost), format!("zone {name}"))]
            } else {
                vec![
                    sp(1),
                    seg(Tok::Hue(theme::Hue::Amber), format!("zone {name} !")),
                ]
            }
        }
    }
}

/// Compose the right-aligned cluster for a workspace header. Keeping the
/// token width and the complete cluster width together lets `build_sidebar`
/// copy the same geometry into the hit model without a second layout pass.
fn workspace_right_cluster(
    row: &crate::sidebar::SidebarRow,
    pool: Option<(usize, usize)>,
    content_cols: usize,
) -> (Vec<crate::seg::Seg>, Option<usize>) {
    use crate::seg::{seg, sp};

    let warm = pool
        .filter(|(_, target)| *target > 0)
        .map(|(ready, target)| {
            let tok = if ready >= target {
                crate::seg::Tok::Slot(S::Accent)
            } else {
                crate::seg::Tok::Slot(S::Dim)
            };
            vec![seg(tok, format!("warm {ready}/{target} "))]
        })
        .unwrap_or_default();
    let warm_width = crate::seg::seg_width(&warm);
    let mq_available = content_cols
        .saturating_sub(WORKSPACE_LABEL_FLOOR + warm_width + usize::from(!warm.is_empty()));
    let mq = row
        .mq_rollup
        .and_then(|rollup| crate::sidebar_mq::token(rollup, mq_available));
    let mq_width = mq.as_ref().map(|token| token.width);
    let mut right = mq.map(|token| token.segments).unwrap_or_default();
    if !right.is_empty() && !warm.is_empty() {
        right.push(sp(1));
    }
    right.extend(warm);
    (right, mq_width)
}

/// Compose the on-screen line(s) for one visible row. Workspace/host headers
/// are the project tier (bold accent label, own lead glyph); folder headers
/// the quieter group tier (plain label, faint glyph + count); section banners
/// render like the "WORKSPACES" title; worktrees are a name/status split. `is_cursor` renders the
/// name in full (vs dim) for the highlighted row; `show_detail` grows a second
/// detail line carrying the branch + secondary metadata (env / backend / PR /
/// unread / disk), gated by the focused-detail policy. `slot` is the Ctrl+1..9
/// quick-jump digit for switchable workspace rows. Every line starts with a
/// 1-col gutter so the focus bar can overpaint col 0.
#[allow(clippy::too_many_arguments)]
fn compose_row_lines(
    row: &crate::sidebar::SidebarRow,
    window_title: Option<&str>,
    preview: Option<&crate::chrome::PreviewView>,
    is_cursor: bool,
    show_detail: bool,
    is_last: bool,
    slot: Option<u8>,
    // Warm-spare-pool `(ready, target)` for THIS row — `Some` only on the active
    // workspace's row (pool is per-workspace); `None` hides the chip.
    pool: Option<(usize, usize)>,
    content_cols: usize,
    mq_geometry: &mut Option<(usize, usize)>,
    disp: &SidebarDisplay,
    // This row's ancestor guide bits ([`ancestor_guides`]); read by the
    // Worktree, BatchGroup and ShowMore arms only.
    guides: u8,
) -> Vec<crate::seg::Line> {
    use crate::seg::{Line, Seg, Tok, seg, sp};
    use crate::sidebar::{ActivityState, RowKind};
    use thegn_core::pipeline_report::display_cell;
    let gl = crate::caps::active_glyphs();
    let caret = |collapsed: bool| {
        if collapsed {
            gl.caret_closed // ▸
        } else {
            gl.caret_open // ▾
        }
    };

    match row.kind {
        RowKind::Workspace | RowKind::TerminalHost => {
            let mut l = vec![sp(1)];
            // Quick-jump digit on a switchable workspace row (Ctrl+1..9).
            // ALWAYS reserve the 3-col gutter (mirroring the worktree rows)
            // so headers and their carets sit at a stable column instead of
            // shifting 3 cells right the moment the sidebar takes focus.
            match slot {
                // Leading space keeps the digit off the cursor bar (col 0).
                Some(n) if row.kind == RowKind::Workspace => {
                    l.push(seg(Tok::Slot(S::Faint), format!(" {n} ")));
                }
                _ => l.push(sp(3)),
            }
            l.push(seg(Tok::Slot(S::Faint), caret(row.collapsed)));
            l.push(sp(1));
            if row.kind == RowKind::TerminalHost {
                // Host group glyph: local vs remote (from the rep connection).
                // Stays `Dim` — the glyph carries local-vs-remote meaning, not
                // tier; the label below is what takes the project treatment.
                let local = row
                    .terminal_connection
                    .as_deref()
                    .map(str::is_empty)
                    .unwrap_or(true);
                let host = if local { gl.host_local } else { gl.host_remote };
                l.push(seg(Tok::Slot(S::Dim), format!("{host} ")));
            } else if row.dir {
                // A non-git "dir" workspace gets a home/dir glyph to read apart.
                l.push(seg(Tok::Slot(S::Accent), format!("{} ", gl.dir)));
            } else {
                // A plain git workspace takes the tier's own marker: the
                // generic emphasis diamond (`◆`, ASCII `*`).
                l.push(seg(Tok::Slot(S::Accent), format!("{} ", gl.diamond_filled)));
            }
            let mut summary_width = 0;
            if row.kind == RowKind::Workspace && row.child_count > 0 {
                if let Some(stats) = row.group_stats
                    && stats.marker != ActivityState::None
                {
                    l.push(seg(
                        activity_dot_tok(stats.marker, stats.marker_blocked),
                        activity_dot_glyph(stats.marker),
                    ));
                    l.push(sp(1));
                    summary_width += 2;
                }
                let count = format!("+{}", row.child_count);
                summary_width += count.len() + 1;
                l.push(seg(Tok::Slot(S::Ghost), format!("{count} ")));
            }
            l.push(seg(Tok::Slot(S::Accent), display_cell(&row.label)).bold());
            let (right, mq_width) =
                workspace_right_cluster(row, pool, content_cols.saturating_sub(summary_width));
            *mq_geometry = mq_width.map(|width| (width, crate::seg::seg_width(&right)));
            // Zone chip: only when label + chip + right cluster all fit.
            let chip = zone_chip(row);
            if !chip.is_empty()
                && crate::seg::seg_width(&l)
                    + crate::seg::seg_width(&chip)
                    + 1
                    + crate::seg::seg_width(&right)
                    <= content_cols
            {
                l.extend(chip);
            }
            if right.is_empty() {
                vec![Line::Segs(l)]
            } else {
                vec![Line::Split { l, r: right }]
            }
        }
        RowKind::SectionHeading => vec![Line::Segs(vec![
            sp(1),
            seg(Tok::Slot(S::Text), display_cell(&row.label)).bold(),
        ])],
        RowKind::EmptyHint => vec![Line::Segs(vec![
            sp(3),
            seg(Tok::Slot(S::Faint), display_cell(&row.label)),
        ])],
        // The row-limit toggle: indented at its group's child depth (under
        // the entries it reveals) and in the focus colour so it reads as a
        // control, not as one more entry.
        // It closes its group with the corner connector, carrying any
        // ancestor guides; the text column is unchanged.
        RowKind::ShowMore => {
            let mut l = vec![sp(1), sp(3)];
            l.extend(tree_lead(row.depth, true, guides));
            l.push(seg(Tok::Slot(S::Focus), show_more_text(row)));
            vec![Line::Segs(l)]
        }
        // A derived `Pipelines` group under a workspace: caret + name + how
        // many lanes it holds. It reads like a folder because it behaves like
        // one (collapse/expand), and is toned plain rather than bold so a
        // derived folder never outranks the user's own.
        RowKind::PipelineGroup => {
            let label = if row.child_count > 0 {
                format!("{} ({})", display_cell(&row.label), row.child_count)
            } else {
                display_cell(&row.label)
            };
            vec![Line::Segs(vec![
                sp(1),
                sp(2),
                seg(Tok::Slot(S::Faint), caret(row.collapsed)),
                sp(1),
                seg(Tok::Slot(S::Text), label),
            ])]
        }
        // A derived lane folder: caret + the issue id it is named from, one
        // level in from its group's caret.
        RowKind::PipelineLane => {
            let label = if row.child_count > 0 {
                format!("{} ({})", display_cell(&row.label), row.child_count)
            } else {
                display_cell(&row.label)
            };
            vec![Line::Segs(vec![
                sp(1),
                sp(4),
                seg(Tok::Slot(S::Faint), caret(row.collapsed)),
                sp(1),
                seg(Tok::Slot(S::Text), label),
            ])]
        }
        // The derived "Other" group of external worktrees: folder-shaped
        // (caret + label + count) but toned one step quieter than a real
        // folder and without the folder glyph — it is a holding area for
        // worktrees another tool made, not something the user filed.
        RowKind::OtherGroup => vec![Line::Segs(vec![
            sp(1),
            sp(2),
            seg(Tok::Slot(S::Faint), caret(row.collapsed)),
            sp(1),
            seg(Tok::Slot(S::Dim), display_cell(&row.label)),
            seg(Tok::Slot(S::Ghost), format!(" ({})", row.child_count)),
        ])],
        // A derived batch row (loose worktrees sharing a batch token): caret,
        // rollup marker, label and member count at its members' guide column;
        // the right cluster counts who needs you, who is working, who is done.
        // `row.active` is set by the fold pass when any member is the active
        // worktree (`visible_index_of_active` skips `BatchGroup`).
        RowKind::BatchGroup => {
            let stats = row.group_stats.unwrap_or_default();
            let mut l = vec![sp(1), sp(3)];
            // Open, the next row is its own member: close the connector when no
            // later sibling at this depth follows (the guide bit for this level).
            let closes =
                is_last || (1..=8).contains(&row.depth) && guides & (1u8 << (row.depth - 1)) == 0;
            l.extend(tree_lead(row.depth, closes, guides));
            l.push(seg(Tok::Slot(S::Faint), caret(row.collapsed)));
            l.push(sp(1));
            if matches!(stats.marker, ActivityState::None) {
                l.push(sp(1));
            } else {
                l.push(seg(
                    activity_dot_tok(stats.marker, stats.marker_blocked),
                    activity_dot_glyph(stats.marker),
                ));
            }
            l.push(sp(1));
            let tone = if row.active {
                Tok::Slot(S::Focus)
            } else {
                Tok::Slot(S::Text)
            };
            let label = seg(tone, display_cell(&row.label));
            let emphasize_group = match disp.emphasize {
                thegn_core::config::SidebarEmphasis::Ready
                | thegn_core::config::SidebarEmphasis::Activity
                | thegn_core::config::SidebarEmphasis::Off => false,
                thegn_core::config::SidebarEmphasis::Attention => stats.blocked > 0,
            };
            l.push(if emphasize_group { label.bold() } else { label });
            l.push(seg(Tok::Slot(S::Faint), format!(" ({})", row.child_count)));

            // The label and count win: the right cluster gets only what the
            // whole left cluster leaves, dropping parts rather than clipping.
            let left_w = crate::seg::seg_width(&l);
            let r = batch_right_cluster(&stats, content_cols.saturating_sub(left_w + 1));
            if r.is_empty() {
                vec![Line::Segs(l)]
            } else {
                vec![Line::SplitMinLeft { l, r, min_l: 16 }]
            }
        }
        RowKind::Folder => {
            // Label = bare folder name (rename/delete seed from it); the
            // filed-count decoration is render-only and rides one tier down,
            // so the name itself reads plain under the bold workspace headers.
            let mut l = vec![
                sp(1),
                sp(2),
                seg(Tok::Slot(S::Faint), caret(row.collapsed)),
                sp(1),
                seg(Tok::Slot(S::Faint), format!("{} ", gl.folder)), // ▪
                seg(Tok::Slot(S::Text), display_cell(&row.label)),
            ];
            if row.child_count > 0 {
                l.push(seg(Tok::Slot(S::Faint), format!(" ({})", row.child_count)));
            }
            vec![Line::Segs(l)]
        }
        RowKind::Terminal => {
            // Remote (ssh AND mosh — the transport distinction carries no
            // user signal) vs local shell.
            let remote = row
                .terminal_connection
                .as_deref()
                .is_some_and(|c| c.starts_with("ssh") || c.starts_with("mosh"));
            let host = if remote {
                gl.host_remote
            } else {
                gl.host_local
            };
            let mut l = vec![sp(1)];
            l.extend(tree_lead(row.depth, is_last, 0));
            l.push(seg(Tok::Slot(S::Dim), format!("{host} ")));
            l.push(seg(Tok::Slot(S::Dim), display_cell(&row.label)));
            vec![Line::Segs(l)]
        }
        RowKind::Worktree | RowKind::PipelineWorktree => {
            // Left cluster: gutter, Alt+1..9 jump digit, tree connector,
            // activity dot, the dynamic name, then the agent glyph.
            let mut left = vec![sp(1)];
            left.push(match slot {
                Some(n) => seg(Tok::Slot(S::Faint), format!(" {n} ")),
                None => sp(3), // reserve digit gutter → tree connectors stay aligned (#10+, dormant)
            });
            left.extend(tree_lead(row.depth, is_last, guides));
            if matches!(row.activity, ActivityState::None) {
                left.push(sp(2)); // keep names aligned with dotted rows
            } else {
                let dot_tone = if row.folder_gone {
                    Tok::Slot(S::Ghost)
                } else {
                    activity_dot_tok(row.activity, row_is_blocked(row))
                };
                left.push(seg(dot_tone, activity_dot_glyph(row.activity)));
                left.push(sp(1));
            }
            // The pipeline stage tag rides right behind the dot: dot = "is it
            // working / does it want you", tag = "on what". Faint, so it reads
            // as context rather than competing with the worktree name.
            if let Some(tag) = stage_tag(row) {
                left.push(seg(Tok::Slot(S::Faint), tag));
            }
            let (name_fg, name_bold) = name_tone(row, is_cursor, disp.emphasize);
            // Flat cross-workspace layout tags each row with its repo, dim, so
            // a cross-repo list still shows which workspace a worktree is in.
            if let Some(prefix) = &row.repo_prefix {
                left.push(seg(
                    Tok::Slot(S::Faint),
                    format!("{}/", display_cell(prefix)),
                ));
            }
            // Main line is the dynamic name (OSC window title) or the branch; PR
            // moves to a compact right-cluster chip + the focused detail line.
            // `label` (the full title) feeds the echo compare; the screen
            // shows a batch member without its shared batch prefix.
            let label = row_title(window_title, row);
            let name = seg(
                name_fg,
                display_cell(shown_name(&label, row.batch_prefix.as_deref())),
            );
            left.push(if name_bold { name.bold() } else { name });
            if is_cursor && let Some(reason) = emphasis_reason(row, disp.emphasize) {
                left.push(sp(2));
                left.push(seg(Tok::Slot(S::Faint), format!("· {reason}")));
            }
            if row.folder_gone {
                left.push(sp(1));
                left.push(seg(Tok::Slot(S::Ghost), "folder gone"));
            }
            if let Some(meta) = row.branch_meta.as_ref() {
                if disp.show_commits
                    && let Some(count) = meta.ahead_base
                    && count > 0
                {
                    left.push(sp(1));
                    left.push(seg(
                        Tok::Slot(S::Dim),
                        crate::sidebar_detail::format_badge(&disp.commit_badge, count, "{n}c"),
                    ));
                }
                if disp.show_behind_base
                    && let Some(count) = meta.behind_base
                    && count > 0
                {
                    left.push(sp(1));
                    left.push(seg(
                        Tok::Hue(theme::Hue::Amber),
                        crate::sidebar_detail::format_badge(&disp.behind_badge, count, "{n}b"),
                    ));
                }
            }
            for value in row.plugin_fields.iter().filter(|value| {
                value.slot == thegn_core::plugin_api::RowFieldSlot::Badge
                    && !display_cell(&value.text).is_empty()
                    && disp.detail_fields.iter().any(|entry| {
                        matches!(
                            entry,
                            thegn_core::config::DetailEntry::Plugin { plugin, field }
                                if plugin == &value.plugin && field == &value.field
                        )
                    })
            }) {
                left.push(sp(1));
                left.push(seg(
                    crate::sidebar_detail::plugin_role(value.role),
                    display_cell(&thegn_core::pipeline_report::display_clip(
                        &display_cell(&value.text),
                        12,
                    )),
                ));
            }

            // Right cluster (always-on): git status icon + uncommitted diff stat +
            // ahead/behind + PR chip + alert badge (the rest moves to the detail).
            let mut right: Vec<Seg> = Vec::new();
            let push_sp = |v: &mut Vec<Seg>| {
                if !v.is_empty() {
                    v.push(sp(1));
                }
            };
            if let Some(g) = row.git {
                if g.dirty && disp.show_status_icon {
                    right.push(seg(Tok::Hue(theme::Hue::Amber), disp.status_glyph())); // ●
                }
                if g.submodule_dirty && disp.show_submodules {
                    push_sp(&mut right);
                    right.push(seg(Tok::Hue(theme::Hue::Purple), gl.submodule));
                }
                if disp.show_diff_stat {
                    use thegn_svc::git::DiffCount;
                    if g.add == DiffCount::Unavailable || g.del == DiffCount::Unavailable {
                        push_sp(&mut right);
                        right.push(seg(Tok::Hue(theme::Hue::Amber), "?"));
                    } else {
                        if g.add == DiffCount::Binary || g.del == DiffCount::Binary {
                            push_sp(&mut right);
                            right.push(seg(Tok::Slot(S::Dim), "bin"));
                        }
                        match g.add {
                            DiffCount::Exact(n) if n > 0 => {
                                push_sp(&mut right);
                                right.push(seg(Tok::Hue(theme::Hue::Green), format!("+{n}")));
                            }
                            DiffCount::Capped => {
                                push_sp(&mut right);
                                right.push(seg(Tok::Hue(theme::Hue::Green), "+capped"));
                            }
                            DiffCount::Exact(_) | DiffCount::Binary | DiffCount::Unavailable => {}
                        }
                        match g.del {
                            DiffCount::Exact(n) if n > 0 => {
                                push_sp(&mut right);
                                right.push(seg(Tok::Hue(theme::Hue::Red), format!("-{n}")));
                            }
                            DiffCount::Capped => {
                                push_sp(&mut right);
                                right.push(seg(Tok::Hue(theme::Hue::Red), "-capped"));
                            }
                            DiffCount::Exact(_) | DiffCount::Binary | DiffCount::Unavailable => {}
                        }
                    }
                }
                if disp.show_ahead_behind {
                    if g.ahead > 0 {
                        push_sp(&mut right);
                        right.push(seg(
                            Tok::Slot(S::Dim),
                            format!("{}{}", disp.ahead_glyph(), g.ahead),
                        )); // ↑N
                    }
                    if g.behind > 0 {
                        push_sp(&mut right);
                        right.push(seg(
                            Tok::Slot(S::Dim),
                            format!("{}{}", disp.behind_glyph(), g.behind),
                        )); // ↓N
                    }
                }
                // jujutsu-colocated marker (ĵ; ASCII `j`), caps-routed.
                if g.jj && disp.show_jj {
                    push_sp(&mut right);
                    right.push(seg(Tok::Slot(S::Dim), gl.jj));
                }
            }
            if let Some(preview) = preview {
                push_sp(&mut right);
                let (tone, marker) = match preview.status {
                    thegn_core::preview::PreviewStatus::Up => {
                        (Tok::Hue(theme::Hue::Green), gl.dot_filled)
                    }
                    thegn_core::preview::PreviewStatus::Seen => {
                        (Tok::Hue(theme::Hue::Amber), gl.dot_hollow)
                    }
                    thegn_core::preview::PreviewStatus::Down => {
                        (Tok::Hue(theme::Hue::Red), gl.cross)
                    }
                    thegn_core::preview::PreviewStatus::Unknown => {
                        (Tok::Hue(theme::Hue::Amber), gl.dot_hollow)
                    }
                };
                right.push(seg(tone, format!("{marker}:{}", preview.port)));
            }
            // Compact open-PR chip (⬡ N) — the full `PR #N` moves to the detail
            // line. Spaced like the ⚠ chip: ⬡ renders over-wide in most fonts
            // and would otherwise crowd the number.
            if disp.show_pr_chip
                && let Some(n) = row.pr_number
            {
                push_sp(&mut right);
                right.push(seg(
                    Tok::Hue(theme::Hue::Green),
                    format!("{} {}", gl.hex, n),
                ));
            }
            if row.alert_count > 0 {
                push_sp(&mut right);
                right.push(seg(
                    Tok::Hue(theme::Hue::Red),
                    format!("{} {}", gl.warn, row.alert_count),
                ));
                // ⚠N (caps-routed → `!N` in ASCII)
            }
            if row
                .worktree_path
                .as_deref()
                .is_some_and(crate::hibernator::is_hibernated)
            {
                push_sp(&mut right);
                right.push(seg(Tok::Slot(S::Dim), gl.moon.to_string())); // ⏾ hibernated
            }

            // Remote sandbox health: a dot (green ok / amber warn / faint
            // unknown) plus the warning text clipped to a short chip. Only
            // worktrees the sampler has a reading for carry it.
            if let Some((level, note)) = row
                .worktree_path
                .as_deref()
                .and_then(|path| thegn_core::remote_health::global().badge(path))
            {
                push_sp(&mut right);
                right.extend(remote_health_segs(level, note.as_deref(), gl));
            }

            let mut lines = vec![if right.is_empty() {
                Line::Segs(left)
            } else {
                // Guarantee the row keeps its identity: the left cluster
                // (gutter + connectors + NAME) holds at least its lead plus a
                // readable name slice before badges take space — plain
                // `Split` lets a badge-heavy right cluster (`● +1234 -567 ↑9
                // ↓9 ⬡12 ⚠3`) erase the name entirely at the default width.
                Line::SplitMinLeft {
                    l: left,
                    r: right,
                    min_l: 18,
                }
            }];
            if show_detail
                && let Some(detail) = {
                    let (lead, lead_cols) = detail_tree_lead(row.depth, is_last, guides);
                    crate::sidebar_detail::compose_detail_line_guided(
                        row,
                        disp,
                        crate::sidebar_detail::unix_now(),
                        crate::sidebar_detail::title_echo(row, disp, &label),
                        lead,
                        lead_cols,
                        content_cols,
                    )
                }
            {
                lines.push(detail);
            }
            lines
        }
    }
}

/// The label of a [`crate::sidebar::RowKind::ShowMore`] row: `… show N more`
/// while its group is truncated, `show fewer` while expanded.
pub(crate) fn show_more_text(row: &crate::sidebar::SidebarRow) -> String {
    if row.collapsed {
        format!(
            "{} show {} more",
            crate::caps::active_glyphs().ellipsis,
            row.child_count
        )
    } else {
        "show fewer".to_string()
    }
}

/// The slim-rail line for one row, fitted to the rail's ~4 cols. Worktrees and
/// terminals keep their identity (activity dot + first letter); workspaces show
/// a bold initial so repo boundaries stay legible; structural rows (folders,
/// host groups, the section banner) render a faint divider; empty hints vanish.
fn compose_rail_line(row: &crate::sidebar::SidebarRow) -> crate::seg::Line {
    use crate::seg::{Line, Tok, seg, sp};
    use crate::sidebar::{ActivityState, RowKind};
    use thegn_core::pipeline_report::display_cell;
    let gl = crate::caps::active_glyphs();
    let initial = |label: &str| -> String {
        label
            .chars()
            .next()
            .map(|c| c.to_string())
            .unwrap_or_default()
    };
    match row.kind {
        RowKind::Worktree | RowKind::PipelineWorktree | RowKind::Terminal => {
            let dot = if matches!(row.activity, ActivityState::None) {
                seg(Tok::Slot(S::Ghost2), gl.middot) // · placeholder keeps the column
            } else {
                seg(
                    activity_dot_tok(row.activity, row_is_blocked(row)),
                    activity_dot_glyph(row.activity),
                )
            };
            let fg = if row.active {
                Tok::Slot(S::Focus)
            } else {
                Tok::Slot(S::Dim)
            };
            Line::Segs(vec![
                sp(1),
                dot,
                sp(1),
                seg(fg, initial(&display_cell(&row.label))),
            ])
        }
        // Workspace summaries use the same dot column as worktree activity so
        // urgency survives when the full header is compacted to the rail.
        RowKind::Workspace => {
            let marker = row
                .group_stats
                .map(|stats| (stats.marker, stats.marker_blocked));
            let dot = match marker {
                Some((state, blocked)) if state != ActivityState::None => {
                    seg(activity_dot_tok(state, blocked), activity_dot_glyph(state))
                }
                _ => seg(Tok::Slot(S::Ghost2), gl.middot),
            };
            Line::Segs(vec![
                sp(1),
                dot,
                sp(1),
                seg(
                    crate::sidebar_mq::rail_tone(row.mq_rollup),
                    initial(&display_cell(&row.label)),
                )
                .bold(),
            ])
        }
        // Hints carry no identity worth a rail row; render an empty line.
        RowKind::EmptyHint => Line::Blank,
        // A batch row: its rollup marker (a ghost middot when quiet) and a
        // dim initial, in the worktree rows' dot/letter columns.
        RowKind::BatchGroup => {
            let marker = row.group_stats.map(|s| (s.marker, s.marker_blocked));
            let dot = match marker {
                Some((state, blocked)) if !matches!(state, ActivityState::None) => {
                    seg(activity_dot_tok(state, blocked), activity_dot_glyph(state))
                }
                _ => seg(Tok::Slot(S::Ghost2), gl.middot),
            };
            Line::Segs(vec![
                sp(1),
                dot,
                sp(1),
                seg(Tok::Slot(S::Dim), initial(&display_cell(&row.label))),
            ])
        }
        // The row-limit toggle: an ellipsis in the focus colour (a click
        // still flips it).
        RowKind::ShowMore => Line::Segs(vec![
            sp(1),
            seg(Tok::Slot(S::Focus), crate::caps::active_glyphs().ellipsis),
        ]),
        // Everything else (folder, host group, pipeline group) gets a dim
        // divider.
        _ => Line::Segs(vec![sp(1), seg(Tok::Slot(S::Faint), gl.box_h)]),
    }
}

fn draw_row_menu(
    surface: &mut Surface,
    rect: Rect,
    frame: &SidebarFrame,
    menu: &RowMenu,
    accent: ColorAttribute,
) {
    use thegn_core::pipeline_report::display_cell;
    let gl = crate::caps::active_glyphs();
    let mrect = menu_rect(rect, frame, menu);
    // The other `layer::open_layer` bypass (hand-rolled rows, no card). It draws
    // inside the sidebar, where the pane caret never sits, but register the
    // cover anyway so this isn't a hole waiting for a layout change.
    crate::caret::cover(mrect);
    let width = mrect.cols;
    let (start, rows) = menu_window(menu.entries.len(), menu.cursor, mrect.rows);
    for (i, entry) in menu.entries.iter().enumerate().skip(start).take(rows) {
        let y = mrect.y + i - start;
        let sel = i == menu.cursor;
        // Panel2/Raise so the menu reads as raised above the Panel-tinted zone.
        let bg = if sel { col(S::Raise) } else { col(S::Panel2) };
        fill(
            surface,
            Rect {
                x: rect.x,
                y,
                cols: width,
                rows: 1,
            },
            bg,
        );
        if entry.is_separator() {
            let rule = gl.box_h.repeat(width.saturating_sub(2));
            draw_text(surface, rect.x + 1, y, &rule, col(S::Border), bg, width);
            continue;
        }
        let fg = if entry.danger {
            theme_color(theme::RED)
        } else if sel {
            accent
        } else {
            col(S::Text)
        };
        draw_text(
            surface,
            rect.x + 1,
            y,
            &format!("{} {}", gl.chevron, display_cell(&entry.label)),
            fg,
            bg,
            width.saturating_sub(1),
        );
        // Right-aligned key chip: the menu doubles as key discovery.
        if let Some(key) = entry.key {
            let kw = unicode_width::UnicodeWidthStr::width(key) + 1;
            if width > kw + 4 {
                draw_text(surface, rect.x + width - kw, y, key, col(S::Faint), bg, kw);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sidebar::RowKind;

    #[test]
    fn remote_health_cluster_dot_and_clipped_warning() {
        use thegn_core::remote_health::HealthLevel;
        let gl = crate::caps::active_glyphs();
        let text = |v: Vec<crate::seg::Seg>| v.iter().map(|s| s.text.clone()).collect::<String>();
        let ok = remote_health_segs(HealthLevel::Ok, Some("ignored"), gl);
        assert_eq!(ok.len(), 1, "an ok sandbox is a bare dot");
        let unknown = remote_health_segs(HealthLevel::Unknown, None, gl);
        assert_eq!(unknown.len(), 1);
        assert_ne!(text(ok), text(unknown), "ok and unknown glyphs differ");
        let warn = remote_health_segs(
            HealthLevel::Warn,
            Some("sprite restarted: likely out of memory (3.7 GB of 4.0 GB used)"),
            gl,
        );
        let warn_text = text(warn);
        assert!(warn_text.contains("sprite restarted"), "{warn_text}");
        assert!(
            unicode_width::UnicodeWidthStr::width(warn_text.as_str()) <= 1 + 1 + 18,
            "{warn_text}"
        );
    }

    fn entry(id: &str) -> RowMenuEntry {
        RowMenuEntry {
            label: id.to_string(),
            id: id.to_string(),
            key: None,
            danger: false,
        }
    }

    /// The two "awaiting you" states split by colour, not by glyph: an agent
    /// blocked on a question keeps the loud red slot, while a merely-finished
    /// turn gets the calmer amber one. Seen-vs-unread stays the filled/hollow
    /// glyph distinction, so both dimensions read independently.
    #[test]
    fn awaiting_dot_is_red_when_blocked_and_amber_when_merely_finished() {
        use crate::seg::Tok;
        use crate::sidebar::ActivityState;

        let row = |tier: Option<thegn_core::attention::AttentionTier>| {
            let mut r = crate::sidebar::SidebarRow::base(RowKind::Worktree, 1, "app/feat", "app");
            r.attention = tier.map(|tier| thegn_core::attention::AttentionScore {
                tier,
                sub: 0,
                reason: thegn_core::attention::AttentionReason::Idle,
                since: None,
                episode: 0,
            });
            r
        };
        let blocked = row(Some(thegn_core::attention::AttentionTier::Blocked));
        let finished = row(Some(thegn_core::attention::AttentionTier::Waiting));
        let no_score = row(None);

        for state in [ActivityState::Waiting, ActivityState::Read] {
            assert_eq!(
                activity_dot_tok(state, row_is_blocked(&blocked)),
                Tok::Slot(S::ActivityWaiting),
                "{state:?} with a blocked tier must stay red"
            );
            // Anything short of `Blocked` — including no score at all — is
            // "finished, your turn" rather than "stuck on a question".
            for r in [&finished, &no_score] {
                assert_eq!(
                    activity_dot_tok(state, row_is_blocked(r)),
                    Tok::Slot(S::ActivityDone),
                    "{state:?} without a blocked tier must be amber"
                );
            }
        }

        // Unread-vs-seen remains the glyph axis, independent of the colour.
        let g = crate::caps::active_glyphs();
        assert_eq!(activity_dot_glyph(ActivityState::Waiting), g.dot_filled);
        assert_eq!(activity_dot_glyph(ActivityState::Read), g.dot_hollow);

        // Working is unaffected by blocked-ness, and a dotless row stays dotless.
        assert_eq!(
            activity_dot_tok(ActivityState::Active, true),
            Tok::Slot(S::ActivityActive)
        );
        assert_eq!(activity_dot_glyph(ActivityState::None), "");
    }

    #[test]
    fn menu_step_skips_separators_both_directions() {
        let entries = vec![
            entry("a"),
            RowMenuEntry::separator(),
            entry("b"),
            entry("c"),
        ];
        // Forward from 0 skips the separator at 1 and lands on 2.
        assert_eq!(menu_step(&entries, 0, 1), 2);
        // Backward from 2 skips the separator and lands on 0.
        assert_eq!(menu_step(&entries, 2, -1), 0);
        // Forward within a contiguous run.
        assert_eq!(menu_step(&entries, 2, 1), 3);
    }

    #[test]
    fn menu_step_clamps_at_edges() {
        let entries = vec![entry("a"), entry("b")];
        // No selectable entry past the end ⇒ unchanged.
        assert_eq!(menu_step(&entries, 1, 1), 1);
        // Nothing before the start ⇒ unchanged.
        assert_eq!(menu_step(&entries, 0, -1), 0);
        // A trailing separator with nothing beyond it ⇒ stay put.
        let trailing = vec![entry("a"), RowMenuEntry::separator()];
        assert_eq!(menu_step(&trailing, 0, 1), 0);
    }

    #[test]
    fn sidebar_drag_rule_preserves_the_scrollbar_gutter() {
        use crate::sidebar::{RowKind, SidebarRow};

        let rect = Rect {
            x: 0,
            y: 0,
            cols: 12,
            rows: 6,
        };
        let model = FrameModel {
            sidebar_rows: (0..8)
                .map(|index| {
                    SidebarRow::base(RowKind::Worktree, 0, format!("item-{index}"), "example")
                })
                .collect(),
            sidebar_drag: Some(crate::sidebar_view::SidebarDragViz {
                source: Some(1),
                spot: DragSpotViz::InsertBefore(0),
            }),
            ..FrameModel::default()
        };
        let frame = build_sidebar(&model, rect, 0);
        let scrollbar = frame.scrollbar.expect("overflow reserves a scrollbar");
        assert_eq!(frame.content_cols, rect.cols - 1);
        let rule_y = frame
            .rows
            .iter()
            .find(|placement| placement.visible_index == 0)
            .expect("first row is visible")
            .y;
        assert!(rule_y >= scrollbar.y && rule_y < scrollbar.y + scrollbar.rows);

        let mut surface = Surface::new(rect.cols, rect.rows);
        draw_sidebar(&mut surface, rect, &model);

        assert_eq!(
            surface.screen_cells()[rule_y][scrollbar.x].str(),
            crate::caps::active_glyphs().half_block_r,
            "the insertion rule must leave the scrollbar cell visible"
        );
    }

    #[test]
    fn sidebar_hint_labels_align_after_wide_chords() {
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 16,
            rows: 3,
        };
        let tips = vec![
            ("界".to_string(), "wide label".to_string()),
            ("x".to_string(), "narrow label".to_string()),
        ];
        let mut surface = Surface::new(rect.cols, rect.rows);

        draw_sidebar_hints(&mut surface, rect, &tips);

        assert_eq!(surface.screen_cells()[1][4].str(), "w");
        assert_eq!(surface.screen_cells()[2][4].str(), "n");
    }

    #[test]
    fn row_menu_key_chip_right_aligns_by_display_width() {
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 10,
            rows: 6,
        };
        let model = FrameModel::default();
        let frame = build_sidebar(&model, rect, 0);
        let menu = RowMenu {
            entries: vec![RowMenuEntry::new("wide-key", "Wide key", Some("界"))],
            ..RowMenu::default()
        };
        let mut surface = Surface::new(rect.cols, rect.rows);

        draw_row_menu(&mut surface, rect, &frame, &menu, col(S::Text));

        let menu_y = menu_rect(rect, &frame, &menu).y;
        assert_eq!(surface.screen_cells()[menu_y][7].str(), "界");
    }

    #[test]
    fn menu_window_keeps_the_cursor_visible_and_hit_tests_full_indices() {
        let menu = RowMenu {
            entries: (0..5).map(|index| entry(&index.to_string())).collect(),
            cursor: 4,
            ..RowMenu::default()
        };
        let (start, rows) = menu_window(menu.entries.len(), menu.cursor, 3);
        assert_eq!((start, rows), (2, 3));
        assert_eq!(start + rows - 1, menu.cursor);

        let rect = Rect {
            x: 0,
            y: 7,
            cols: 10,
            rows,
        };
        assert_eq!(menu_entry_at(&menu, rect, 7), Some(2));
        assert_eq!(menu_entry_at(&menu, rect, 9), Some(4));
        assert_eq!(menu_entry_at(&menu, rect, 10), None);
    }

    #[test]
    fn scroll_to_reveal_keeps_cursor_visible() {
        // Ten single-height rows, a 4-row window.
        let heights = vec![1usize; 10];
        // Cursor near the top with desired 0 ⇒ no scroll.
        assert_eq!(scroll_to_reveal(&heights, 1, 4, 0), 0);
        // Cursor below the window ⇒ scroll so the cursor fits.
        let scroll = scroll_to_reveal(&heights, 7, 4, 0);
        assert!(
            (4..=7).contains(&scroll),
            "cursor 7 fits in a 4-row window: {scroll}"
        );
        // Scroll never advances past the cursor.
        assert!(scroll_to_reveal(&heights, 3, 4, 9) <= 3);
    }

    #[test]
    fn scroll_to_reveal_degenerate_inputs() {
        assert_eq!(scroll_to_reveal(&[], 0, 4, 0), 0);
        assert_eq!(scroll_to_reveal(&[1, 1], 0, 0, 0), 0);
        // A cursor past the end is clamped to the last row.
        assert_eq!(scroll_to_reveal(&[1, 1, 1], 99, 3, 0), 0);
    }

    #[test]
    fn max_scroll_is_zero_when_the_list_fits() {
        assert_eq!(max_sidebar_scroll(&[], 4), 0);
        assert_eq!(max_sidebar_scroll(&[1, 1, 1], 4), 0);
        // Exactly full still needs no scrolling.
        assert_eq!(max_sidebar_scroll(&[1, 1, 1, 1], 4), 0);
    }

    #[test]
    fn max_scroll_reaches_the_last_row() {
        // Ten 1-cell rows in a 4-row window: the end of the list is at 6.
        assert_eq!(max_sidebar_scroll(&[1usize; 10], 4), 6);
        // Two-line rows halve it: heights [2,2,2,2] in 4 rows ⇒ top 2.
        assert_eq!(max_sidebar_scroll(&[2, 2, 2, 2], 4), 2);
        // Mixed: [1,2,1,1] in 3 rows ⇒ the tail from 2 sums to 2 (fits),
        // from 1 it sums to 4 (doesn't).
        assert_eq!(max_sidebar_scroll(&[1, 2, 1, 1], 3), 2);
    }

    #[test]
    fn max_scroll_general_property_holds() {
        // The defining property: the tail from `max` fits, and the tail from
        // one row earlier does not (unless `max` is already 0).
        for heights in [
            vec![1usize; 10],
            vec![2, 1, 2, 1, 3, 1],
            vec![1, 1, 5, 1],
            vec![3],
        ] {
            for list_rows in 1..=8 {
                let m = max_sidebar_scroll(&heights, list_rows);
                let tail: usize = heights[m..].iter().sum();
                if m > 0 {
                    assert!(
                        tail <= list_rows,
                        "tail from {m} must fit in {list_rows}: {heights:?}"
                    );
                    let bigger: usize = heights[m - 1..].iter().sum();
                    assert!(
                        bigger > list_rows,
                        "one row earlier must NOT fit: {heights:?} / {list_rows}"
                    );
                }
                assert!(m < heights.len(), "max scroll stays a valid top index");
            }
        }
    }

    #[test]
    fn scroll_to_reveal_never_strands_the_tail() {
        // The reported bug: with the cursor at the very bottom, the window must
        // reach the end of the list — and an over-eager `desired` must not
        // scroll past it into blank space.
        let heights = vec![1usize; 10];
        assert_eq!(scroll_to_reveal(&heights, 9, 4, 0), 6);
        assert_eq!(scroll_to_reveal(&heights, 9, 4, 99), 6);
    }

    #[test]
    fn scroll_honors_desired_between_the_bounds() {
        // THE regression this change exists to prevent. The old clamp did
        // `desired.min(cursor)`, so a window deliberately scrolled to 4 with
        // the cursor at 5 collapsed back to the cursor's minimum fit (2).
        // A viewport is only pinned by its own bounds, not by the cursor.
        let heights = vec![1usize; 10];
        assert_eq!(scroll_to_reveal(&heights, 5, 4, 4), 4);
    }

    #[test]
    fn scroll_to_reveal_survives_a_row_taller_than_the_window() {
        // A 2-line detail row in a 1-row window can never "fit"; the walk must
        // still terminate and stay in range rather than spin or overflow.
        let heights = vec![2usize, 2, 2];
        for cursor in 0..3 {
            for desired in 0..4 {
                let s = scroll_to_reveal(&heights, cursor, 1, desired);
                assert!(s <= cursor, "scroll {s} must not pass cursor {cursor}");
            }
        }
    }

    #[test]
    fn scroll_invariants_hold_exhaustively() {
        // Whatever the shape, the resolved window must contain the cursor's
        // last line (when it can fit at all) and never pass the cursor.
        for heights in [vec![1usize; 8], vec![2, 1, 2, 1, 1], vec![1, 2, 1, 2, 1, 1]] {
            for list_rows in 1..=6 {
                for cursor in 0..heights.len() {
                    for desired in 0..=heights.len() {
                        let s = scroll_to_reveal(&heights, cursor, list_rows, desired);
                        assert!(s <= cursor, "scroll {s} passed cursor {cursor}");
                        // Walk the window and confirm the cursor row lands in it
                        // whenever a single row that tall could fit at all.
                        if heights[cursor] <= list_rows {
                            let used: usize = heights[s..cursor].iter().sum();
                            assert!(
                                used + heights[cursor] <= list_rows,
                                "cursor {cursor} not fully visible from scroll {s} \
                                 ({heights:?}, list_rows {list_rows})"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn sidebar_window_counts_hidden_above_and_below() {
        let heights = vec![1usize; 10];
        // Top of a 4-row window: nothing above, six rows below.
        let w = sidebar_window(&heights, 4, 0);
        assert_eq!((w.hidden_above, w.hidden_below), (0, 6));
        assert_eq!((w.first_visible, w.last_visible), (0, 3));
        assert_eq!(w.total_cells, 10);
        // Scrolled to the end: nothing hidden below — this is what the "N more"
        // chip keys off, so it must go quiet exactly when the tail is reachable.
        let w = sidebar_window(&heights, 4, 6);
        assert_eq!((w.hidden_above, w.hidden_below), (6, 0));
        assert_eq!(w.last_visible, 9);
    }

    #[test]
    fn sidebar_window_counts_a_clipped_tail_row_as_shown() {
        // A 2-line row starting on the window's last line gets clipped to one
        // line — but it IS on screen, so counting it as hidden would make the
        // chip claim a row is missing while the user is looking at it.
        let heights = vec![1usize, 1, 2];
        let w = sidebar_window(&heights, 3, 0);
        assert_eq!(w.hidden_below, 0);
        assert_eq!(w.last_visible, 2);
    }

    fn hit(y: usize, height: usize) -> RowHit {
        RowHit {
            visible_index: 0,
            y,
            height,
            kind: RowKind::Worktree,
            pin_key: String::new(),
            caret_x: None,
            lead_gap: 0,
            mq_span: None,
        }
    }

    #[test]
    fn row_at_maps_screen_row_into_row_bounds() {
        // Row 0 spans y=2 (height 2 ⇒ rows 2,3); row 1 spans y=4 (height 1).
        let hits = vec![hit(2, 2), hit(4, 1)];
        assert!(row_at(&hits, 1).is_none(), "above the first row");
        assert_eq!(row_at(&hits, 2).map(|h| h.y), Some(2));
        assert_eq!(
            row_at(&hits, 3).map(|h| h.y),
            Some(2),
            "second line of a 2-high row"
        );
        assert_eq!(row_at(&hits, 4).map(|h| h.y), Some(4));
        assert!(row_at(&hits, 5).is_none(), "below the last row");
    }

    #[test]
    fn sidebar_row_at_matches_painted_rows_after_scroll() {
        use crate::sidebar::SidebarRow;

        let rect = Rect {
            x: 0,
            y: 0,
            cols: 24,
            rows: 5,
        };
        let mut model = FrameModel {
            sidebar_rows: (0..8)
                .map(|index| {
                    SidebarRow::base(RowKind::Worktree, 0, format!("item-{index}"), "example")
                })
                .collect(),
            ..FrameModel::default()
        };

        for scroll in [0, 3] {
            model.sidebar_scroll = scroll;
            let mut surface = Surface::new(rect.cols, rect.rows);
            draw_sidebar(&mut surface, rect, &model);
            let painted = surface.screen_chars_to_string();
            let hits = hit_rows(&model, rect);
            let expected = if scroll == 0 {
                [None, None, Some(0), Some(1), Some(2)]
            } else {
                [None, None, Some(3), Some(4), Some(5)]
            };
            for (screen_y, visible_index) in expected.into_iter().enumerate() {
                assert_eq!(
                    row_at(&hits, screen_y).map(|row| row.visible_index),
                    visible_index,
                    "screen row {screen_y}, scroll={scroll}"
                );
                if let Some(index) = visible_index {
                    let label = &model.sidebar_rows[index].label;
                    let painted_row = painted.lines().nth(screen_y).unwrap_or_default();
                    assert!(
                        painted_row.contains(label),
                        "screen row {screen_y} should paint {label:?}: {painted_row:?}"
                    );
                }
            }
            assert_eq!(hits.len(), 3, "all three painted list rows are hittable");
        }

        model.sidebar_scroll = 0;
        let top = hit_rows(&model, rect);
        model.sidebar_scroll = 3;
        let scrolled = hit_rows(&model, rect);
        assert_ne!(
            top.first().map(|hit| hit.visible_index),
            scrolled.first().map(|hit| hit.visible_index),
            "scrolling rebuilds the visible hit rows"
        );
    }

    #[test]
    fn row_at_clamped_matches_row_at_inside_the_rows() {
        // Same fixture: row 0 spans y=2..3, row 1 is y=4. Over a painted row the
        // clamp must not perturb the resolution the strict test already gives.
        let hits = vec![hit(2, 2), hit(4, 1)];
        for my in 2..=4 {
            assert_eq!(
                row_at_clamped(&hits, my).map(|h| h.y),
                row_at(&hits, my).map(|h| h.y),
                "my={my} is over a painted row"
            );
        }
    }

    #[test]
    fn row_at_clamped_pulls_the_blank_tail_onto_the_last_row() {
        // `row_at` returns None here — that None is the dead drop zone at the
        // bottom of the sidebar, which is inside the rect and looks like list.
        let hits = vec![hit(2, 2), hit(4, 1)];
        assert_eq!(row_at_clamped(&hits, 5).map(|h| h.y), Some(4));
        assert_eq!(row_at_clamped(&hits, 99).map(|h| h.y), Some(4));
    }

    #[test]
    fn row_at_clamped_pulls_above_the_first_row_onto_it() {
        let hits = vec![hit(2, 2), hit(4, 1)];
        assert_eq!(row_at_clamped(&hits, 1).map(|h| h.y), Some(2));
        assert_eq!(row_at_clamped(&hits, 0).map(|h| h.y), Some(2));
    }

    #[test]
    fn row_at_clamped_has_nothing_to_clamp_to_when_no_rows_are_painted() {
        assert!(row_at_clamped(&[], 0).is_none());
        assert!(row_at_clamped(&[], 7).is_none());
    }

    // Regression: focusing the sidebar expands rows to a detail line
    // (`show_detail` + `compose_detail_line`), growing their heights and pushing
    // every row below downward. Paint (`draw_sidebar`) and the click hit-test
    // (`hit_rows`) share this `build_sidebar` pass, so a click MUST be resolved
    // against the focus state that was actually PAINTED. Flipping
    // `sidebar_focused` before the hit-test (the bug: `run.rs` used to set
    // `sb.focused = true` + sync before `on_left_press`) resolves the click
    // against the taller, not-yet-painted layout and lands it on the wrong
    // (higher) row — persistently, since activating a row hands focus back to the
    // center pane so every sidebar click is a focus transition. This locks that
    // focus really does shift the geometry.
    #[test]
    fn focus_expands_rows_and_shifts_geometry() {
        use crate::sidebar::SidebarRow;
        use thegn_core::config::FocusDetail;
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 40,
            rows: 20,
        };
        let dirty = thegn_svc::git::BranchMeta {
            dirty_files: Some(2),
            ..Default::default()
        };
        let mut model = FrameModel {
            sidebar_rows: vec![
                // With no window title the title line is the branch, so the
                // detail's branch field is echoed away (b164). The rows carry
                // the git-scan metadata a real worktree row has, which is what
                // the detail line shows.
                SidebarRow {
                    folder_gone: false,
                    branch: Some("feature/a".into()),
                    branch_meta: Some(dirty.clone()),
                    ..SidebarRow::base(RowKind::Worktree, 1, "feat-a", "ws")
                },
                SidebarRow {
                    folder_gone: false,
                    branch: Some("feature/b".into()),
                    branch_meta: Some(dirty),
                    ..SidebarRow::base(RowKind::Worktree, 1, "feat-b", "ws")
                },
            ],
            ..FrameModel::default()
        };
        // Detail-on-focus for all rows, so a focused row grows a second line
        // carrying its dirty count.
        model.sidebar_display = SidebarDisplay {
            focus_detail: FocusDetail::All,
            detail_when: thegn_core::config::DetailWhen::Focused,
            detail_branch: true,
            ..SidebarDisplay::default()
        };
        let y_of = |f: &SidebarFrame, idx: usize| {
            f.rows.iter().find(|p| p.visible_index == idx).map(|p| p.y)
        };

        model.sidebar_focused = false;
        let compact = build_sidebar(&model, rect, 0);
        model.sidebar_focused = true;
        let focused = build_sidebar(&model, rect, 0);

        // Same rows, same rect — but the second row sits lower once focused,
        // because the first row grew a detail line. A hit-test that used the
        // focused geometry against the compact pixels would mis-resolve by that
        // delta.
        assert!(
            y_of(&focused, 1) > y_of(&compact, 1),
            "focus must push the second row down: compact={:?} focused={:?}",
            y_of(&compact, 1),
            y_of(&focused, 1),
        );
    }

    /// Two one-workspace trees back to back — the THE-64 shape the workspace
    /// separator gap exists for. alpha: header + worktree; beta: same.
    fn two_ws_rows() -> Vec<crate::sidebar::SidebarRow> {
        use crate::sidebar::SidebarRow;
        vec![
            SidebarRow::base(RowKind::Workspace, 0, "alpha", "alpha"),
            SidebarRow::base(RowKind::Worktree, 1, "wt0", "alpha"),
            SidebarRow::base(RowKind::Workspace, 0, "beta", "beta"),
            SidebarRow::base(RowKind::Worktree, 1, "wt1", "beta"),
        ]
    }

    #[test]
    fn header_tiers_are_distinguishable_without_color() {
        // The tier ladder is carried by weight + glyph, not color: a workspace
        // label is bold in the accent slot behind the tier diamond; a folder
        // label is plain with a faint glyph and a faint split-out count.
        // Asserted on the composed segs (slot tokens + bold flags), never on
        // resolved colors — mono quantization may collapse the slots and the
        // contract must survive.
        use crate::seg::Line;
        let disp = SidebarDisplay::default();
        let gl = crate::caps::active_glyphs();

        let mut ws = crate::sidebar::SidebarRow::base(RowKind::Workspace, 0, "alpha", "alpha");
        ws.dir = false;
        let lines = compose_row_lines(
            &ws, None, None, false, false, true, None, None, 40, &mut None, &disp, 0,
        );
        let Line::Segs(segs) = &lines[0] else {
            panic!(
                "workspace row composes to one Segs line, got {:?}",
                lines[0]
            )
        };
        let label = segs.last().unwrap();
        assert_eq!(label.text, "alpha");
        assert!(label.bold, "the workspace label is the bold tier");
        assert_eq!(label.fg, crate::seg::Tok::Slot(S::Accent));
        assert!(
            segs.iter().any(|s| s.text.trim() == gl.diamond_filled),
            "a plain git workspace carries the tier diamond"
        );

        let mut folder = crate::sidebar::SidebarRow::base(RowKind::Folder, 1, "Merged", "alpha");
        folder.child_count = 3;
        let lines = compose_row_lines(
            &folder, None, None, false, false, true, None, None, 40, &mut None, &disp, 0,
        );
        let Line::Segs(segs) = &lines[0] else {
            panic!("folder row composes to one Segs line, got {:?}", lines[0])
        };
        let label = segs.iter().find(|s| s.text == "Merged").unwrap();
        assert!(
            !label.bold,
            "a folder label is NOT bold — tier 2 against tier 1"
        );
        assert_eq!(label.fg, crate::seg::Tok::Slot(S::Text));
        assert!(
            segs.iter()
                .any(|s| s.text == " (3)" && s.fg == crate::seg::Tok::Slot(S::Faint)),
            "the filed count is split out and dropped a tier"
        );
        assert!(
            segs.iter()
                .any(|s| s.text.trim() == gl.folder && s.fg == crate::seg::Tok::Slot(S::Faint)),
            "the folder glyph dropped to faint"
        );
    }

    #[test]
    fn submodule_indicator_is_separate_caps_safe_and_toggleable() {
        use crate::sidebar::{GitGlyphs, SidebarRow};
        let mut row = SidebarRow::base(RowKind::Worktree, 1, "feature", "app");
        row.git = Some(GitGlyphs {
            dirty: false,
            submodule_dirty: true,
            ..GitGlyphs::default()
        });
        let text = |display: &SidebarDisplay| -> String {
            compose_row_lines(
                &row, None, None, false, false, true, None, None, 40, &mut None, display, 0,
            )
            .into_iter()
            .flat_map(|line| match line {
                crate::seg::Line::Segs(segments)
                | crate::seg::Line::Split { r: segments, .. }
                | crate::seg::Line::SplitMinLeft { r: segments, .. } => segments,
                _ => Vec::new(),
            })
            .map(|segment| segment.text)
            .collect()
        };
        let shown = text(&SidebarDisplay::default());
        assert!(shown.contains(crate::caps::active_glyphs().submodule));
        let hidden = text(&SidebarDisplay {
            show_submodules: false,
            ..SidebarDisplay::default()
        });
        assert!(!hidden.contains(crate::caps::active_glyphs().submodule));
    }

    #[test]
    fn jj_marker_is_caps_routed_and_toggleable() {
        use crate::sidebar::{GitGlyphs, SidebarRow};
        let mut row = SidebarRow::base(RowKind::Worktree, 1, "feature", "app");
        row.git = Some(GitGlyphs {
            jj: true,
            ..GitGlyphs::default()
        });
        let texts = |row: &SidebarRow, display: &SidebarDisplay| -> Vec<String> {
            compose_row_lines(
                row, None, None, false, false, true, None, None, 40, &mut None, display, 0,
            )
            .into_iter()
            .flat_map(|line| match line {
                crate::seg::Line::Segs(segments)
                | crate::seg::Line::Split { r: segments, .. }
                | crate::seg::Line::SplitMinLeft { r: segments, .. } => segments,
                _ => Vec::new(),
            })
            .map(|segment| segment.text.clone())
            .collect()
        };
        // Positive control: the marker already renders at the base; pin its caps
        // and toggle contract.
        let marker = crate::caps::active_glyphs().jj;
        assert!(
            texts(&row, &SidebarDisplay::default())
                .iter()
                .any(|segment| segment.as_str() == marker)
        );
        assert!(
            !texts(
                &row,
                &SidebarDisplay {
                    show_jj: false,
                    ..SidebarDisplay::default()
                }
            )
            .iter()
            .any(|segment| segment.as_str() == marker)
        );

        row.git = Some(GitGlyphs::default());
        assert!(
            !texts(&row, &SidebarDisplay::default())
                .iter()
                .any(|segment| segment.as_str() == marker)
        );
    }

    #[test]
    fn workspace_queue_token_fits_before_warm_and_shares_its_hit_span() {
        use crate::seg::{Line, Tok};
        use thegn_core::merge_queue_view::{MqRollup, MqTier};

        let mut row = crate::sidebar::SidebarRow::base(RowKind::Workspace, 0, "alpha", "alpha");
        row.mq_rollup = Some(MqRollup {
            tier: MqTier::Blocked,
            count: 2,
        });
        let wide = compose_row_lines(
            &row,
            None,
            None,
            false,
            false,
            true,
            None,
            Some((1, 2)),
            40,
            &mut None,
            &SidebarDisplay::default(),
            0,
        );
        let Line::Split { r, .. } = &wide[0] else {
            panic!("queue and warm tokens must use a split line")
        };
        assert_eq!(
            r[0].text,
            format!("2 {}", crate::caps::active_glyphs().flag)
        );
        assert_eq!(r[0].fg, Tok::Hue(theme::Hue::Red));
        assert_eq!(r[2].text, "warm 1/2 ");

        let narrow = compose_row_lines(
            &row,
            None,
            None,
            false,
            false,
            true,
            None,
            None,
            12,
            &mut None,
            &SidebarDisplay::default(),
            0,
        );
        let Line::Split { r, .. } = &narrow[0] else {
            panic!("marker fallback still uses a split line")
        };
        assert_eq!(r[0].text, crate::caps::active_glyphs().flag);

        let model = FrameModel {
            sidebar_rows: vec![row],
            sidebar_display: SidebarDisplay::default(),
            pool: Some((1, 2)),
            ..Default::default()
        };
        let rect = Rect {
            x: 3,
            y: 0,
            cols: 40,
            rows: 8,
        };
        let frame = build_sidebar(&model, rect, 0);
        let painted = frame.rows[0].mq_span.expect("token hit span");
        let hits = hit_rows(&model, rect);
        assert_eq!(hits[0].mq_span, Some(painted));
        assert!(painted.0 < painted.1);
        assert!(painted.1 <= rect.x + rect.cols);
    }

    #[test]
    fn narrow_folded_workspace_header_keeps_summary_and_mq_token() {
        use crate::seg::{Line, Tok, cut, seg_width};
        use crate::sidebar::fold::GroupStats;
        use thegn_core::merge_queue_view::{MqRollup, MqTier};

        let mut row = crate::sidebar::SidebarRow::base(
            RowKind::Workspace,
            0,
            "a-very-long-workspace-name",
            "workspace",
        );
        row.child_count = 7;
        row.group_stats = Some(GroupStats {
            lanes: 7,
            marker: crate::sidebar::ActivityState::Waiting,
            marker_blocked: true,
            ..GroupStats::default()
        });
        row.mq_rollup = Some(MqRollup {
            tier: MqTier::Blocked,
            count: 1,
        });
        let width = 24;
        let lines = compose_row_lines(
            &row,
            None,
            None,
            false,
            false,
            true,
            None,
            None,
            width,
            &mut None,
            &SidebarDisplay::default(),
            0,
        );
        let Line::Split { l, r } = &lines[0] else {
            panic!("the MQ token retains its right-aligned hit geometry")
        };
        let right = cut(r, width);
        let left_width = width.saturating_sub(seg_width(&right) + usize::from(!right.is_empty()));
        let left = cut(l, left_width);
        let left_text = left
            .iter()
            .map(|segment| segment.text.as_str())
            .collect::<String>();
        let right_text = right
            .iter()
            .map(|segment| segment.text.as_str())
            .collect::<String>();
        assert!(
            left_text.contains("+7"),
            "hidden count survives clipping: {left_text:?}"
        );
        assert!(
            left.iter()
                // A blocked marker takes the waiting slot (`activity_dot_tok`);
                // red is reserved for Failed.
                .any(|segment| segment.fg == Tok::Slot(S::ActivityWaiting)),
            "blocked urgency marker survives clipping"
        );
        assert!(right_text.contains(crate::caps::active_glyphs().flag));
        assert!(!left_text.contains("a-very-long-workspace-name"));

        let Line::Segs(rail) = compose_rail_line(&row) else {
            panic!("workspace rail row stays in its four-cell dot and initial layout")
        };
        assert_eq!(
            rail[1].text,
            activity_dot_glyph(crate::sidebar::ActivityState::Waiting)
        );
        assert_eq!(rail[3].text, "a");
    }

    #[test]
    fn rail_queue_rollup_tints_only_the_existing_workspace_initial() {
        use crate::seg::{Line, Tok};
        use thegn_core::merge_queue_view::{MqRollup, MqTier};

        let mut row = crate::sidebar::SidebarRow::base(RowKind::Workspace, 0, "alpha", "alpha");
        row.mq_rollup = Some(MqRollup {
            tier: MqTier::Working,
            count: 1,
        });
        let model = FrameModel {
            sidebar_rows: vec![row],
            sidebar_rail: true,
            ..Default::default()
        };
        let frame = build_sidebar(
            &model,
            Rect {
                x: 0,
                y: 0,
                cols: 4,
                rows: 2,
            },
            0,
        );
        assert_eq!(frame.rows[0].mq_span, None);
        let Line::Segs(segs) = &frame.rows[0].lines[0] else {
            panic!("rail workspace must stay one line")
        };
        let initial = segs.iter().find(|s| s.text == "a").unwrap();
        assert_eq!(initial.fg, Tok::Hue(theme::Hue::Amber));
    }

    #[test]
    fn only_the_project_tier_is_banded() {
        // `row_bg`: workspace + host keep the recessed band; a folder falls
        // through to the plain panel tint (the band says "a repo starts here").
        let model = FrameModel {
            sidebar_rows: vec![
                crate::sidebar::SidebarRow::base(RowKind::Workspace, 0, "alpha", "alpha"),
                crate::sidebar::SidebarRow::base(RowKind::TerminalHost, 0, "shells", "alpha"),
                crate::sidebar::SidebarRow::base(RowKind::Folder, 1, "Merged", "alpha"),
                crate::sidebar::SidebarRow::base(RowKind::SectionHeading, 0, "TERMINALS", "alpha"),
                crate::sidebar::SidebarRow::base(RowKind::Worktree, 1, "feat", "alpha"),
            ],
            ..Default::default()
        };
        // A cursor past the end, no marks, nothing active: the plain banding
        // policy is what is under test. Parity is pinned false so this asserts
        // the band, not the block tint (which `block_parity` covers).
        let cursor = usize::MAX;
        let bg = |i: usize| row_bg(&model.sidebar_rows[i], i, cursor, false, &model);
        assert_eq!(bg(0), crate::seg::Tok::Slot(S::Bg0));
        assert_eq!(
            bg(1),
            crate::seg::Tok::Slot(S::Bg0),
            "hosts band with workspaces"
        );
        assert_eq!(
            bg(2),
            crate::seg::Tok::Slot(S::Panel),
            "a folder is no longer banded"
        );
        assert_eq!(bg(3), crate::seg::Tok::Slot(S::Panel));
        assert_eq!(bg(4), crate::seg::Tok::Slot(S::Panel));

        // The header band OUTRANKS the block tint: a header on an alt-tinted
        // block still reads as the darkest row, which is what keeps the two
        // signals from fighting once the blank divider row is gone.
        let alt = |i: usize| row_bg(&model.sidebar_rows[i], i, cursor, true, &model);
        assert_eq!(alt(0), crate::seg::Tok::Slot(S::Bg0));
        assert_eq!(alt(1), crate::seg::Tok::Slot(S::Bg0));
        assert_eq!(alt(2), crate::seg::Tok::Slot(S::PanelAlt));
        assert_eq!(alt(4), crate::seg::Tok::Slot(S::PanelAlt));
    }

    /// Rows for the TERMINALS banner case: the one remaining lead gap.
    fn banner_rows() -> Vec<crate::sidebar::SidebarRow> {
        use crate::sidebar::SidebarRow;
        vec![
            SidebarRow::base(RowKind::Workspace, 0, "alpha", "alpha"),
            SidebarRow::base(RowKind::Worktree, 1, "wt0", "alpha"),
            SidebarRow::base(RowKind::SectionHeading, 0, "TERMINALS", ""),
            SidebarRow::base(RowKind::TerminalHost, 0, "local", "local"),
        ]
    }

    #[test]
    fn project_blocks_alternate_tint_instead_of_gapping() {
        // THE-64 spent a blank ROW on each project boundary. It is now a
        // background tint carried by the whole block, so the boundary reads the
        // same and the list costs nothing extra: `two_ws_rows` lays out as four
        // 1-row rows either way.
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 30,
            rows: 40,
        };
        let on = FrameModel {
            sidebar_rows: two_ws_rows(),
            ..Default::default()
        };
        let off = FrameModel {
            sidebar_rows: two_ws_rows(),
            sidebar_display: SidebarDisplay {
                dividers: false,
                ..Default::default()
            },
            ..Default::default()
        };

        assert_eq!(sidebar_geom(&on, rect).heights, vec![1, 1, 1, 1]);
        assert_eq!(
            sidebar_geom(&off, rect).heights,
            vec![1, 1, 1, 1],
            "on and off differ only in colour now"
        );

        let frame_on = build_sidebar(&on, rect, 0);
        assert!(
            frame_on.rows.iter().all(|p| p.lead_gap == 0),
            "no project row carries a blank line any more"
        );
        let bg =
            |f: &SidebarFrame, vi: usize| f.rows.iter().find(|p| p.visible_index == vi).unwrap().bg;
        // The first block keeps the base tint; the second takes the alternate,
        // and each block carries its own worktrees with it. (Row 0 is the
        // cursor, which outranks both by design — see `row_bg`'s precedence.)
        assert_eq!(bg(&frame_on, 1), crate::seg::Tok::Slot(S::Panel));
        assert_eq!(
            bg(&frame_on, 2),
            crate::seg::Tok::Slot(S::Bg0),
            "header band"
        );
        assert_eq!(bg(&frame_on, 3), crate::seg::Tok::Slot(S::PanelAlt));

        // Off ⇒ one uniform tint, the pre-THE-64 dense look.
        let frame_off = build_sidebar(&off, rect, 0);
        assert_eq!(bg(&frame_off, 1), crate::seg::Tok::Slot(S::Panel));
        assert_eq!(bg(&frame_off, 3), crate::seg::Tok::Slot(S::Panel));
    }

    #[test]
    fn block_parity_alternates_per_project_and_resets_at_a_banner() {
        use crate::sidebar::SidebarRow;
        let rows = vec![
            SidebarRow::base(RowKind::Workspace, 0, "alpha", "alpha"),
            SidebarRow::base(RowKind::Worktree, 1, "wt0", "alpha"),
            SidebarRow::base(RowKind::Folder, 1, "Merged", "alpha"),
            SidebarRow::base(RowKind::Workspace, 0, "beta", "beta"),
            SidebarRow::base(RowKind::PipelineGroup, 1, "Pipelines", "beta"),
            SidebarRow::base(RowKind::Workspace, 0, "gamma", "gamma"),
            SidebarRow::base(RowKind::SectionHeading, 0, "TERMINALS", ""),
            SidebarRow::base(RowKind::TerminalHost, 0, "local", "local"),
            SidebarRow::base(RowKind::Terminal, 1, "sh", "local"),
        ];
        let visible: Vec<&SidebarRow> = rows.iter().collect();
        assert_eq!(
            block_parity(&visible),
            vec![
                false, false, false, // alpha and everything under it
                true, true,  // beta, its Pipelines folder riding the same tint
                false, // gamma
                false, false, false, // the banner resets; TERMINALS opens on the base
            ]
        );
    }

    #[test]
    fn the_block_tint_survives_the_rail_and_a_filter() {
        // Unlike the blank row it replaced, a background fill costs no layout
        // rows — so the boundary keeps reading in the two modes where the gap
        // had to be suppressed.
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 30,
            rows: 40,
        };
        let rail = FrameModel {
            sidebar_rows: two_ws_rows(),
            sidebar_rail: true,
            ..Default::default()
        };
        let filtering = FrameModel {
            sidebar_rows: two_ws_rows(),
            sidebar_filtering: true,
            ..Default::default()
        };
        let filtered = FrameModel {
            sidebar_rows: two_ws_rows(),
            sidebar_filter: "wt".into(),
            ..Default::default()
        };
        for m in [&rail, &filtering, &filtered] {
            let frame = build_sidebar(m, rect, 0);
            assert!(
                frame.rows.iter().all(|p| p.lead_gap == 0),
                "no gaps in this mode: rail={} filtering={} filter={:?}",
                m.sidebar_rail,
                m.sidebar_filtering,
                m.sidebar_filter
            );
            let second = frame.rows.iter().find(|p| p.visible_index == 3).unwrap();
            assert_eq!(
                second.bg,
                crate::seg::Tok::Slot(S::PanelAlt),
                "the second block keeps its tint: rail={} filtering={} filter={:?}",
                m.sidebar_rail,
                m.sidebar_filtering,
                m.sidebar_filter
            );
        }
    }

    #[test]
    fn no_interaction_state_puts_a_blank_row_between_projects() {
        // The blank separator row THE-64 put above each project header is gone
        // (the block tint replaced it), and nothing a user does to the sidebar
        // may bring it back: focus, a drag, a filter, a scroll or the all-rows
        // detail tier. Every placement must tile the list with no blank line in
        // it — the only lead gap left is the TERMINALS banner's, absent here.
        use crate::sidebar::SidebarRow;
        let rows = || -> Vec<SidebarRow> {
            ["alpha", "beta", "gamma"]
                .into_iter()
                .flat_map(|ws| {
                    [
                        SidebarRow::base(RowKind::Workspace, 0, ws, ws),
                        SidebarRow::base(RowKind::Worktree, 1, "home", ws),
                        SidebarRow::base(RowKind::Worktree, 1, "tg/feature", ws),
                    ]
                })
                .collect()
        };
        let tall = Rect {
            x: 0,
            y: 0,
            cols: 30,
            rows: 40,
        };
        // header + blank ⇒ 6 list rows for 9 visible rows, so it scrolls.
        let short = Rect { rows: 8, ..tall };
        let mk = |edit: &dyn Fn(&mut FrameModel)| {
            let mut m = FrameModel {
                sidebar_rows: rows(),
                sidebar_display: SidebarDisplay {
                    focus_detail: thegn_core::config::FocusDetail::Cursor,
                    ..Default::default()
                },
                ..Default::default()
            };
            edit(&mut m);
            m
        };
        let cases: Vec<(&str, FrameModel, Rect, usize)> = vec![
            ("at rest", mk(&|_| {}), tall, 0),
            ("focused", mk(&|m| m.sidebar_focused = true), tall, 0),
            (
                "focused on a worktree",
                mk(&|m| {
                    m.sidebar_focused = true;
                    m.sidebar_selected = 4;
                }),
                tall,
                0,
            ),
            (
                "mid-drag",
                mk(&|m| {
                    m.sidebar_focused = true;
                    m.sidebar_selected = 1;
                    m.sidebar_drag_lock = Some(SidebarLayoutLock {
                        detail_focused: true,
                        detail_cursor: 1,
                    });
                    m.sidebar_drag = Some(SidebarDragViz {
                        source: Some(1),
                        spot: DragSpotViz::InsertBefore(2),
                    });
                }),
                tall,
                0,
            ),
            ("filtering", mk(&|m| m.sidebar_filtering = true), tall, 0),
            ("filtered", mk(&|m| m.sidebar_filter = "tg".into()), tall, 0),
            (
                "scrolled",
                mk(&|m| {
                    m.sidebar_focused = true;
                    m.sidebar_scroll = 2;
                }),
                short,
                2,
            ),
            (
                "focused, all-rows detail",
                mk(&|m| {
                    m.sidebar_focused = true;
                    m.sidebar_display.focus_detail = thegn_core::config::FocusDetail::All;
                }),
                tall,
                0,
            ),
        ];
        for (name, model, rect, scroll) in &cases {
            let frame = build_sidebar(model, *rect, *scroll);
            assert!(!frame.rows.is_empty(), "{name}: laid out nothing");
            for p in &frame.rows {
                assert_eq!(
                    p.lead_gap, 0,
                    "{name}: row {} carries a gap",
                    p.visible_index
                );
                assert!(
                    !p.lines.iter().any(|l| matches!(l, crate::seg::Line::Blank)),
                    "{name}: row {} paints a blank line",
                    p.visible_index
                );
            }
            for w in frame.rows.windows(2) {
                assert_eq!(
                    w[1].y,
                    w[0].y + w[0].height,
                    "{name}: a hole opened between rows {} and {}",
                    w[0].visible_index,
                    w[1].visible_index
                );
            }
        }
    }

    /// A wide-enough column with room for the mode word and its `hold`.
    fn chip_rect(cols: usize) -> Rect {
        Rect {
            x: 0,
            y: 0,
            cols,
            rows: 40,
        }
    }

    #[test]
    fn sort_chip_names_the_active_mode() {
        for mode in [
            crate::sidebar::SortMode::Manual,
            crate::sidebar::SortMode::Name,
            crate::sidebar::SortMode::Recent,
            crate::sidebar::SortMode::Attention,
            crate::sidebar::SortMode::Live,
        ] {
            let m = FrameModel {
                sidebar_sort: mode,
                ..Default::default()
            };
            let (label, _, _) = sort_chip(&m, chip_rect(40)).expect("chip fits at 40 cols");
            assert!(
                label.contains(mode.as_str()),
                "{mode:?} chip must name its mode, got {label:?}"
            );
        }
    }

    /// `hold` is the freeze's only user-visible signal, and it must not appear
    /// under a sort that never moves rows on its own — that would advertise a
    /// hold the user has no way to observe.
    #[test]
    fn sort_chip_shows_hold_only_when_the_order_is_actually_held() {
        let held = FrameModel {
            sidebar_sort: crate::sidebar::SortMode::Live,
            sidebar_sort_frozen: true,
            ..Default::default()
        };
        let (label, _, _) = sort_chip(&held, chip_rect(40)).unwrap();
        assert!(label.contains("hold"), "got {label:?}");

        let loose = FrameModel {
            sidebar_sort: crate::sidebar::SortMode::Live,
            ..Default::default()
        };
        let (label, _, _) = sort_chip(&loose, chip_rect(40)).unwrap();
        assert!(!label.contains("hold"), "got {label:?}");
    }

    /// Degrade by budget, never by truncation: the `hold` qualifier goes first,
    /// then the whole chip. A clipped mode word reads as a rendering bug.
    #[test]
    fn sort_chip_drops_hold_then_itself_as_the_column_narrows() {
        let m = FrameModel {
            sidebar_sort: crate::sidebar::SortMode::Attention,
            sidebar_sort_frozen: true,
            ..Default::default()
        };
        // " WORKSPACES" (11) + 1 + "attention hold " (15) = 27
        assert!(sort_chip(&m, chip_rect(27)).unwrap().0.contains("hold"));
        // One column short of the held form: keep the mode, drop the qualifier.
        let (label, _, _) = sort_chip(&m, chip_rect(26)).unwrap();
        assert_eq!(label, "attention ");
        // " WORKSPACES" (11) + 1 + "attention " (10) = 22; below that, nothing.
        assert!(sort_chip(&m, chip_rect(22)).is_some());
        assert!(sort_chip(&m, chip_rect(21)).is_none());
        assert!(sort_chip(&m, chip_rect(4)).is_none());
    }

    #[test]
    fn sort_chip_yields_the_header_row_to_the_rail_and_the_filter() {
        let rail = FrameModel {
            sidebar_rail: true,
            ..Default::default()
        };
        let filtering = FrameModel {
            sidebar_filtering: true,
            ..Default::default()
        };
        // A COMMITTED filter still owns the header row, even unfocused.
        let filtered = FrameModel {
            sidebar_filter: "wt".into(),
            ..Default::default()
        };
        for m in [&rail, &filtering, &filtered] {
            assert!(sort_chip(m, chip_rect(40)).is_none());
        }
        // ...and it comes straight back when the filter clears.
        assert!(sort_chip(&FrameModel::default(), chip_rect(40)).is_some());
    }

    /// Paint and hit-test share this span, so it must land inside the column.
    #[test]
    fn sort_chip_is_right_aligned_within_the_column() {
        let m = FrameModel::default();
        let rect = chip_rect(40);
        let (label, x, cols) = sort_chip(&m, rect).unwrap();
        assert_eq!(cols, label.chars().count());
        assert_eq!(x + cols, rect.x + rect.cols, "flush with the right edge");
        assert!(x > rect.x + " WORKSPACES".chars().count());
    }

    #[test]
    fn layout_chip_names_the_layout_left_of_the_sort_chip() {
        for (flat, word) in [(false, "grouped"), (true, "flat")] {
            let m = FrameModel {
                sidebar_flat: flat,
                ..Default::default()
            };
            let chips = header_chips(&m, chip_rect(40));
            let (label, lx, lcols) = chips.layout.expect("layout chip fits at 40 cols");
            let (_, sx, _) = chips.sort.expect("sort chip fits at 40 cols");
            assert_eq!(label, word);
            assert_eq!(lcols, word.len());
            // Two columns apart, so the two words never read as one phrase.
            assert_eq!(lx + lcols + CHIP_GAP, sx);
            assert!(lx > " WORKSPACES".len());
        }
    }

    /// Adding the layout chip must not move the sort chip: it is right-aligned
    /// either way, so the only thing a narrow column costs is the layout chip.
    #[test]
    fn grouped_layout_chip_gives_way_before_the_sort_chip() {
        let m = FrameModel {
            sidebar_sort: crate::sidebar::SortMode::Attention,
            sidebar_sort_frozen: true,
            ..Default::default()
        };
        // 11 + 1 + "grouped" (7) + 2 + "attention hold " (15) = 36
        let wide = header_chips(&m, chip_rect(36));
        assert!(wide.layout.is_some());
        let narrow = header_chips(&m, chip_rect(35));
        assert!(narrow.layout.is_none());
        assert_eq!(narrow.sort.unwrap().0, "attention hold ");
    }

    /// Flat is the state people get stuck in, so its chip is the last thing on
    /// the header row to go: the sort chip drops out first.
    #[test]
    fn flat_layout_chip_outlasts_the_sort_chip() {
        let m = FrameModel {
            sidebar_flat: true,
            sidebar_sort: crate::sidebar::SortMode::Attention,
            sidebar_sort_frozen: true,
            ..Default::default()
        };
        // 11 + 1 + "flat" (4) + 2 + "attention " (10) = 28: hold dropped.
        let c = header_chips(&m, chip_rect(28));
        assert_eq!(c.sort.unwrap().0, "attention ");
        assert!(c.layout.is_some());
        // 11 + 1 + "flat" (4) + 1 trailing = 17: the sort chip is gone.
        let c = header_chips(&m, chip_rect(17));
        assert!(c.sort.is_none());
        let (label, x, cols) = c.layout.unwrap();
        assert_eq!(label, "flat");
        assert_eq!(x + cols + 1, 17, "keeps one column off the edge");
        // Below that, nothing at all rather than a clipped word.
        let c = header_chips(&m, chip_rect(16));
        assert!(c.layout.is_none() && c.sort.is_none());
    }

    #[test]
    fn layout_chip_yields_the_header_row_to_the_rail_and_the_filter() {
        for m in [
            FrameModel {
                sidebar_flat: true,
                sidebar_rail: true,
                ..Default::default()
            },
            FrameModel {
                sidebar_flat: true,
                sidebar_filter: "wt".into(),
                ..Default::default()
            },
        ] {
            assert!(header_chips(&m, chip_rect(40)).layout.is_none());
        }
    }

    #[test]
    fn the_banner_gap_counts_in_scroll_geometry() {
        // The truncation chips and scroll clamp must count the one remaining
        // lead gap (the section banner's breathing row), or "N more" would
        // under-report by exactly that.
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 30,
            rows: 40,
        };
        let model = FrameModel {
            sidebar_rows: banner_rows(),
            ..Default::default()
        };
        let heights = sidebar_geom(&model, rect).heights;
        assert_eq!(heights, vec![1, 1, 2, 1], "the banner owns a leading blank");

        // A 4-row window shows the whole list minus the row the gap pushed out,
        // and needs one more scroll offset than the 4 rows would suggest.
        let list_rows = 4;
        assert_eq!(max_sidebar_scroll(&heights, list_rows), 1);
        let w = sidebar_window(&heights, list_rows, 0);
        assert_eq!(
            w.hidden_below, 1,
            "the gap pushed the last row out of the window"
        );
    }

    #[test]
    fn a_clipped_banner_keeps_its_label() {
        // A partly-fitting gapped row drops its GAP, not its label — and the
        // placement then reports lead_gap 0, so paint and the caret cell stay
        // aligned with what is actually on screen.
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 30,
            rows: 5, // header + blank ⇒ 3 list rows: alpha, wt0, then a clipped banner
        };
        let model = FrameModel {
            sidebar_rows: banner_rows(),
            ..Default::default()
        };
        let frame = build_sidebar(&model, rect, 0);
        let alpha = frame.rows.iter().find(|p| p.visible_index == 0).unwrap();
        assert_eq!(alpha.height, 1);
        let banner = frame.rows.iter().find(|p| p.visible_index == 2).unwrap();
        assert_eq!(banner.height, 1, "clipped to the last list row");
        assert_eq!(banner.lead_gap, 0, "the gap was trimmed, not the label");
        assert_ne!(banner.lines.first(), Some(&crate::seg::Line::Blank));

        let mut s = Surface::new(rect.cols, rect.rows);
        draw_sidebar(&mut s, rect, &model);
        assert!(
            s.screen_chars_to_string().contains("TERMINALS"),
            "a clipped banner is still legible on screen"
        );
    }

    /// The three derived pipeline rows paint through the caps ladder and say
    /// what they are: the group carries a caret and its lane count, the lane a
    /// caret one level in and its worktree count, and the worktree a tree
    /// connector and the basename. Composition only — no literal glyph. (There
    /// is deliberately no age here: the leaves are roster references, not live
    /// rows, so the sidebar never paints clock-dependent text.)
    #[test]
    fn pipeline_group_lane_and_worktree_rows_render_through_the_caps_ladder() {
        use crate::sidebar::SidebarRow;
        let gl = crate::caps::active_glyphs();
        let disp = SidebarDisplay::default();
        let text = |row: &SidebarRow| -> String {
            compose_row_lines(
                row, None, None, false, false, true, None, None, 40, &mut None, &disp, 0,
            )
            .into_iter()
            .flat_map(|l| match l {
                crate::seg::Line::Segs(v) => v,
                _ => Vec::new(),
            })
            .map(|s| s.text)
            .collect()
        };

        let mut group = SidebarRow::base(RowKind::PipelineGroup, 1, "Pipelines", "app");
        group.child_count = 2;
        let painted = text(&group);
        assert!(painted.contains(gl.caret_open), "{painted:?}");
        assert!(painted.contains("Pipelines (2)"), "{painted:?}");
        group.collapsed = true;
        assert!(text(&group).contains(gl.caret_closed));

        let mut lane = SidebarRow::base(RowKind::PipelineLane, 2, "THE-74", "app");
        lane.child_count = 1;
        let painted = text(&lane);
        assert!(painted.contains(gl.caret_open), "{painted:?}");
        assert!(painted.contains("THE-74 (1)"), "{painted:?}");
        lane.collapsed = true;
        assert!(text(&lane).contains(gl.caret_closed));

        let wt = SidebarRow::base(RowKind::PipelineWorktree, 3, "tg-the-74", "app");
        let painted = text(&wt);
        assert!(painted.contains(gl.tree_corner), "{painted:?}");
        assert!(painted.contains("tg-the-74"), "{painted:?}");

        // The derived "Other" group of external worktrees: caret + label +
        // count, folder-shaped, no folder glyph.
        let mut other = SidebarRow::base(RowKind::OtherGroup, 1, "Other", "app");
        other.child_count = 4;
        other.collapsed = true;
        let painted = text(&other);
        assert!(painted.contains(gl.caret_closed), "{painted:?}");
        assert!(painted.contains("Other (4)"), "{painted:?}");
        assert!(!painted.contains(gl.folder), "{painted:?}");
    }

    /// The external-worktree keys ride `from_ui`, which run.rs re-runs on every
    /// config reload — so they apply live. A blank label falls back.
    #[test]
    fn from_ui_carries_the_external_worktree_keys() {
        use thegn_core::config_ui::ExternalWorktrees;
        let d = SidebarDisplay::from_ui(&thegn_core::config::UiConfig::default());
        assert_eq!(d.external_worktrees, ExternalWorktrees::Group);
        assert_eq!(d.other_group_label, "Other");
        assert!(d.other_group_collapsed);
        let ui = thegn_core::config::UiConfig {
            sidebar_external_worktrees: ExternalWorktrees::Hide,
            sidebar_other_group_label: "  ".into(),
            sidebar_other_group_collapsed: false,
            ..Default::default()
        };
        let d = SidebarDisplay::from_ui(&ui);
        assert_eq!(d.external_worktrees, ExternalWorktrees::Hide);
        assert_eq!(d.other_group_label, "Other");
        assert!(!d.other_group_collapsed);
    }

    /// The row-limit and batch keys ride `from_ui`, so the documented defaults
    /// (7 rows, batch once 2 share a token) and a config override both reach the
    /// pure row passes.
    #[test]
    fn from_ui_carries_the_row_limit_and_batch_keys() {
        let d = SidebarDisplay::from_ui(&thegn_core::config::UiConfig::default());
        assert_eq!(d.group_row_limit, 7);
        assert_eq!(d.batch_group_min, 2);
        let ui = thegn_core::config::UiConfig {
            sidebar_group_row_limit: 3,
            sidebar_batch_group_min: 0,
            ..Default::default()
        };
        let d = SidebarDisplay::from_ui(&ui);
        assert_eq!(d.group_row_limit, 3);
        assert_eq!(d.batch_group_min, 0);
    }

    // ─── THE-70: honest quick-jump digits ──────────────────────────────────

    /// Three switchable workspaces interleaved with three Tab-target worktrees,
    /// plus a section heading and an unswitchable workspace that must never take
    /// a slot. The two axes count independently, so the expected numbering is
    /// `[ws1, wt1, ws2, wt2, none, none, ws3, wt3]`.
    fn slot_rows() -> Vec<crate::sidebar::SidebarRow> {
        use crate::sidebar::{RowTarget, SidebarRow};
        let ws = |label: &str| {
            let mut r = SidebarRow::base(RowKind::Workspace, 0, label, label);
            r.worktree_path = Some(format!("/tmp/{label}"));
            r
        };
        let wt = |label: &str, i: usize| {
            let mut r = SidebarRow::base(RowKind::Worktree, 1, label, "ws");
            r.tab_target = Some(RowTarget::Tab(i, 0));
            r
        };
        let mut dead_ws = SidebarRow::base(RowKind::Workspace, 0, "no-path", "no-path");
        dead_ws.worktree_path = None;
        let mut rows = vec![
            ws("a"),
            wt("a1", 0),
            ws("b"),
            wt("b1", 1),
            SidebarRow::base(RowKind::SectionHeading, 0, "TERMINALS", ""),
            dead_ws,
            ws("c"),
            wt("c1", 2),
        ];
        rows[3].kind = RowKind::PipelineWorktree;
        rows
    }

    fn slots_for(model: &FrameModel) -> Vec<Option<u8>> {
        let visible: Vec<&crate::sidebar::SidebarRow> =
            model.sidebar_rows.iter().filter(|r| r.visible).collect();
        quick_jump_slots(model, &visible)
    }

    fn slot_model() -> FrameModel {
        FrameModel {
            sidebar_rows: slot_rows(),
            sidebar_focused: true,
            ..FrameModel::default()
        }
    }

    /// D4's guard: the ONLY state that hides a workspace digit is a terminal
    /// that answered the probe and said `Ctrl+<digit>` is undeliverable. Both
    /// `Some(true)` (answered, supported) and `None` (no probe / silent
    /// terminal / every test / Windows) must be byte-identical to pre-THE-70
    /// behaviour — a regression here silently deletes a working affordance for
    /// everyone whose terminal is merely quiet.
    #[test]
    fn workspace_digits_survive_unknown_and_supported_keyboards() {
        let expected = vec![
            Some(1),
            Some(1),
            Some(2),
            Some(2),
            None,
            None,
            Some(3),
            Some(3),
        ];
        let mut model = slot_model();

        model.ctrl_digits_reportable = None;
        assert_eq!(slots_for(&model), expected, "unknown must not suppress");

        model.ctrl_digits_reportable = Some(true);
        assert_eq!(slots_for(&model), expected, "supported must not suppress");
    }

    /// A terminal that reports `modifyOtherKeys < 2` cannot deliver `Ctrl+1..9`
    /// at all (and misfires — `Ctrl+2` arrives as `Ctrl+Space` and opens the
    /// palette), so the sidebar must stop promising it. The Alt-driven worktree
    /// axis is a different modifier and is untouched.
    #[test]
    fn unreportable_ctrl_digits_hide_only_the_workspace_axis() {
        let mut model = slot_model();
        model.ctrl_digits_reportable = Some(false);
        assert_eq!(
            slots_for(&model),
            vec![None, Some(1), None, Some(2), None, None, None, Some(3)],
        );
    }

    /// `Alt+1..N` is intercepted before the keymap to switch app tabs whenever
    /// there is more than one, so the first N worktree hints were a lie.
    /// Dispatch is unchanged — `Alt+3` still means worktree 3 — so the
    /// numbering must NOT shift; the claimed digits simply stop being shown.
    #[test]
    fn app_tabs_claim_the_low_worktree_digits_without_renumbering() {
        let mut model = slot_model();
        model.app_tabs = vec!["work".into(), "chat".into()];
        assert_eq!(
            slots_for(&model),
            vec![Some(1), None, Some(2), None, None, None, Some(3), Some(3)],
            "two tabs claim worktree 1 and 2; worktree 3 keeps the digit 3",
        );
    }

    /// Risk §4.4: `model.app_tabs` is re-derived every frame in `run.rs`, but a
    /// frame composed before it is stamped carries the empty default. Zero or
    /// one tab means the app-tab switcher never intercepts, so nothing is
    /// claimed — which is also the correct default for an unset field.
    #[test]
    fn zero_or_one_app_tab_claims_no_worktree_digits() {
        let expected = vec![
            Some(1),
            Some(1),
            Some(2),
            Some(2),
            None,
            None,
            Some(3),
            Some(3),
        ];
        let mut model = slot_model();

        assert!(model.app_tabs.is_empty());
        assert_eq!(slots_for(&model), expected, "empty strip claims nothing");

        model.app_tabs = vec!["work".into()];
        assert_eq!(slots_for(&model), expected, "one tab claims nothing");
    }

    /// Unchanged from before THE-70: digits are a focus affordance, so an
    /// unfocused sidebar shows none regardless of probe or app-tab state.
    #[test]
    fn an_unfocused_sidebar_advertises_no_digits() {
        let mut model = slot_model();
        model.sidebar_focused = false;
        model.ctrl_digits_reportable = Some(true);
        model.app_tabs = vec!["work".into(), "chat".into()];
        assert_eq!(slots_for(&model), vec![None; 8]);
    }

    /// The suppressions must not move a single cell: both painters reserve the
    /// 3-column digit gutter for a `None` slot (`sp(3)`), so the caret/tree
    /// connector after it sits at the same column whether the digit is shown,
    /// suppressed, or absent. This is what keeps the e2e baselines still.
    #[test]
    fn suppressing_a_digit_reserves_the_same_gutter() {
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 40,
            rows: 20,
        };
        let mut model = slot_model();
        model.app_tabs = vec!["work".into(), "chat".into()];

        let shown = build_sidebar(&model, rect, 0);
        model.ctrl_digits_reportable = Some(false);
        let hidden = build_sidebar(&model, rect, 0);

        let geom = |f: &SidebarFrame| {
            f.rows
                .iter()
                .map(|p| (p.visible_index, p.y, p.height))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            geom(&shown),
            geom(&hidden),
            "hiding a digit must not shift any row",
        );
        // …and the digit really did disappear from the painted text, so the
        // assertion above is about layout, not about nothing having happened.
        let text = |f: &SidebarFrame, idx: usize| match &f.rows[idx].lines[0] {
            crate::seg::Line::Segs(s) => s.iter().map(|g| g.text.as_str()).collect::<String>(),
            other => panic!("expected a Segs line, got {other:?}"),
        };
        let (ws_shown, ws_hidden) = (text(&shown, 0), text(&hidden, 0));
        // A leading `sp(1)` keeps the digit off the cursor bar, so the gutter is
        // columns 1..4: " 1 " when shown, three spaces when not.
        assert!(ws_shown.starts_with("  1 "), "digit shown: {ws_shown:?}");
        assert!(ws_hidden.starts_with("    "), "digit hidden: {ws_hidden:?}");
        assert_eq!(
            ws_shown.chars().count(),
            ws_hidden.chars().count(),
            "the suppressed digit is replaced by an equal-width gutter",
        );
    }

    #[test]
    fn right_cluster_renders_typed_diff_counts_without_sentinels() {
        use crate::sidebar::{GitGlyphs, SidebarRow};
        use thegn_svc::git::DiffCount;

        let render = |add, del| {
            let mut row = SidebarRow::base(RowKind::Worktree, 1, "feat", "app");
            row.git = Some(GitGlyphs {
                add,
                del,
                ..GitGlyphs::default()
            });
            compose_row_lines(
                &row,
                None,
                None,
                false,
                false,
                true,
                None,
                None,
                40,
                &mut None,
                &SidebarDisplay::default(),
                0,
            )
            .into_iter()
            .flat_map(|line| match line {
                crate::seg::Line::Segs(segs) => segs,
                crate::seg::Line::Split { l, r } | crate::seg::Line::SplitMinLeft { l, r, .. } => {
                    l.into_iter().chain(r).collect()
                }
                _ => Vec::new(),
            })
            .collect::<Vec<_>>()
        };

        let text =
            |segs: &[crate::seg::Seg]| segs.iter().map(|seg| seg.text.as_str()).collect::<String>();

        let binary = text(&render(DiffCount::Binary, DiffCount::Binary));
        assert!(binary.contains("bin"), "{binary:?}");
        assert!(!binary.contains("+0"), "{binary:?}");

        let capped = text(&render(DiffCount::Capped, DiffCount::Capped));
        assert!(capped.contains("+capped"), "{capped:?}");
        assert!(capped.contains("-capped"), "{capped:?}");
        assert!(!capped.contains("4294967295"), "{capped:?}");

        let exact = text(&render(DiffCount::Exact(42), DiffCount::Exact(7)));
        assert!(exact.contains("+42"), "{exact:?}");
        assert!(exact.contains("-7"), "{exact:?}");

        let unavailable = render(DiffCount::Unavailable, DiffCount::Unavailable);
        let unavailable_marks = unavailable
            .iter()
            .filter(|seg| seg.text == "?" && seg.fg == crate::seg::Tok::Hue(theme::Hue::Amber))
            .count();
        assert_eq!(unavailable_marks, 1, "{unavailable:?}");
        let unavailable_text = text(&unavailable);
        assert!(!unavailable_text.contains("+0"), "{unavailable_text:?}");
        assert!(!unavailable_text.contains("-0"), "{unavailable_text:?}");

        let partial = render(DiffCount::Exact(3), DiffCount::Unavailable);
        let partial_marks = partial
            .iter()
            .filter(|seg| seg.text == "?" && seg.fg == crate::seg::Tok::Hue(theme::Hue::Amber))
            .count();
        assert_eq!(partial_marks, 1, "{partial:?}");
        let partial_text = text(&partial);
        assert!(!partial_text.contains("+3"), "{partial_text:?}");
        assert!(!partial_text.contains("-0"), "{partial_text:?}");
    }

    #[test]
    fn show_detail_always_vs_focused() {
        let display = SidebarDisplay {
            detail_when: thegn_core::config::DetailWhen::Always,
            ..SidebarDisplay::default()
        };
        assert!(display.show_detail(false, true));
        let focused = SidebarDisplay {
            detail_when: thegn_core::config::DetailWhen::Focused,
            ..display
        };
        assert!(!focused.show_detail(false, true));
        assert!(focused.show_detail(true, true));
    }

    #[test]
    fn commit_badge_renders_after_label_and_is_clipped_first_at_narrow() {
        use thegn_svc::git::BranchMeta;
        let mut row = crate::sidebar::SidebarRow::base(RowKind::Worktree, 1, "feature", "repo");
        row.branch_meta = Some(BranchMeta {
            ahead_base: Some(5),
            ..BranchMeta::default()
        });
        let line = compose_row_lines(
            &row,
            None,
            None,
            false,
            false,
            true,
            None,
            None,
            24,
            &mut None,
            &SidebarDisplay::default(),
            0,
        )
        .into_iter()
        .next()
        .unwrap();
        let l = match line {
            crate::seg::Line::Segs(segs) => segs,
            crate::seg::Line::SplitMinLeft { l, .. } => l,
            _ => panic!("badges stay in the left identity cluster"),
        };
        let text = l
            .iter()
            .map(|segment| segment.text.as_str())
            .collect::<String>();
        assert!(text.find("feature").unwrap() < text.find("5c").unwrap());
        let clipped = crate::seg::cut(&l, 12);
        let clipped_text = clipped
            .iter()
            .map(|segment| segment.text.as_str())
            .collect::<String>();
        assert!(!clipped_text.contains("5c"), "{clipped_text:?}");
    }

    #[test]
    fn plugin_badge_follows_commit_badge_and_is_clipped_first() {
        use thegn_svc::git::BranchMeta;
        let mut row = crate::sidebar::SidebarRow::base(RowKind::Worktree, 1, "feature", "repo");
        row.branch_meta = Some(BranchMeta {
            ahead_base: Some(5),
            ..BranchMeta::default()
        });
        row.plugin_fields.push(crate::sidebar::PluginFieldValue {
            plugin: "ci".into(),
            field: "check".into(),
            text: "passing-value-that-is-long".into(),
            role: thegn_core::plugin_api::RowRole::Good,
            slot: thegn_core::plugin_api::RowFieldSlot::Badge,
        });
        let display = SidebarDisplay {
            detail_fields: vec![thegn_core::config::DetailEntry::Plugin {
                plugin: "ci".into(),
                field: "check".into(),
            }],
            ..SidebarDisplay::default()
        };
        let line = compose_row_lines(
            &row, None, None, false, false, true, None, None, 32, &mut None, &display, 0,
        )
        .into_iter()
        .next()
        .unwrap();
        let l = match line {
            crate::seg::Line::Segs(segs) => segs,
            crate::seg::Line::SplitMinLeft { l, .. } => l,
            _ => panic!("badges stay in the left identity cluster"),
        };
        let text = l
            .iter()
            .map(|segment| segment.text.as_str())
            .collect::<String>();
        assert!(text.find("5c").unwrap() < text.find("passing").unwrap());
        assert!(l.iter().any(|segment| segment.text.contains('…')));
        let clipped = crate::seg::cut(&l, 12);
        assert!(
            !clipped
                .iter()
                .any(|segment| segment.text.contains("passing"))
        );
    }

    #[test]
    fn badge_hidden_when_zero_or_toggle_off() {
        use thegn_svc::git::BranchMeta;
        let mut row = crate::sidebar::SidebarRow::base(RowKind::Worktree, 1, "feature", "repo");
        row.branch_meta = Some(BranchMeta::default());
        let render = |row: &crate::sidebar::SidebarRow, display: &SidebarDisplay| {
            compose_row_lines(
                row, None, None, false, false, true, None, None, 40, &mut None, display, 0,
            )
            .into_iter()
            .flat_map(|line| match line {
                crate::seg::Line::Segs(segs) => segs,
                crate::seg::Line::Split { l, r } | crate::seg::Line::SplitMinLeft { l, r, .. } => {
                    l.into_iter().chain(r).collect()
                }
                _ => Vec::new(),
            })
            .map(|segment| segment.text)
            .collect::<String>()
        };
        assert!(!render(&row, &SidebarDisplay::default()).contains("2c"));
        row.branch_meta.as_mut().unwrap().ahead_base = Some(2);
        assert!(
            !render(
                &row,
                &SidebarDisplay {
                    show_commits: false,
                    ..SidebarDisplay::default()
                }
            )
            .contains("2c")
        );
    }

    #[test]
    fn hostile_branch_label_is_safe_in_the_sidebar_renderer_with_stable_width() {
        let row = crate::sidebar::SidebarRow::base(
            RowKind::Worktree,
            1,
            "feat\u{202e}界\u{00ad}",
            "repo",
        );
        let lines = compose_row_lines(
            &row,
            None,
            None,
            false,
            false,
            true,
            None,
            None,
            40,
            &mut None,
            &SidebarDisplay::default(),
            0,
        );
        let segments = match &lines[0] {
            crate::seg::Line::Segs(segments) => segments,
            crate::seg::Line::Split { l, r } | crate::seg::Line::SplitMinLeft { l, r, .. } => {
                return assert!(
                    l.iter()
                        .chain(r)
                        .any(|segment| segment.text.contains("feat\u{FFFD}界\u{FFFD}"))
                );
            }
            _ => panic!("worktree row should render as text"),
        };
        assert!(
            segments
                .iter()
                .any(|segment| segment.text == "feat\u{FFFD}界\u{FFFD}")
        );
        assert!(
            segments.iter().all(|segment| {
                segment.width() == thegn_core::ui_text::text_cells(&segment.text)
            })
        );
    }

    #[test]
    fn behind_badge_only_when_enabled() {
        use thegn_svc::git::BranchMeta;
        let mut row = crate::sidebar::SidebarRow::base(RowKind::Worktree, 1, "feature", "repo");
        row.branch_meta = Some(BranchMeta {
            ahead_base: Some(1),
            behind_base: Some(2),
            ..BranchMeta::default()
        });
        let render = |display: &SidebarDisplay| -> Vec<crate::seg::Seg> {
            let mut mq_geometry = None;
            compose_row_lines(
                &row,
                None,
                None,
                false,
                false,
                true,
                None,
                None,
                40,
                &mut mq_geometry,
                display,
                0,
            )
            .into_iter()
            .flat_map(|line| match line {
                crate::seg::Line::Segs(segs) => segs,
                crate::seg::Line::Split { l, r } | crate::seg::Line::SplitMinLeft { l, r, .. } => {
                    l.into_iter().chain(r).collect()
                }
                crate::seg::Line::Blank => Vec::new(),
                _ => Vec::new(),
            })
            .collect()
        };
        let default = render(&SidebarDisplay::default());
        let default_text = default
            .iter()
            .map(|segment| segment.text.as_str())
            .collect::<String>();
        assert!(!default_text.contains("2b"), "{default_text:?}");

        let enabled = SidebarDisplay {
            show_behind_base: true,
            ..SidebarDisplay::default()
        };
        let rendered = render(&enabled);
        assert!(rendered.iter().any(|segment| {
            segment.text == "2b" && segment.fg == crate::seg::Tok::Hue(theme::Hue::Amber)
        }));
    }

    #[test]
    fn heights_pass_agrees_with_compose_for_default_all() {
        use thegn_svc::git::BranchMeta;
        let mut rows = two_ws_rows();
        for index in [1, 3] {
            rows[index].branch_meta = Some(BranchMeta {
                ahead_base: Some(3),
                ..BranchMeta::default()
            });
            rows[index].disk_bytes = Some(1024);
        }
        let model = FrameModel {
            sidebar_rows: rows,
            sidebar_focused: false,
            sidebar_display: SidebarDisplay::from_ui(&thegn_core::config::UiConfig::default()),
            ..FrameModel::default()
        };
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 48,
            rows: 40,
        };
        assert_eq!(sidebar_geom(&model, rect).heights, vec![1, 2, 1, 2]);
        build_sidebar(&model, rect, 0);
    }

    #[test]
    fn ascii_caps_has_no_unicode_in_badge_or_detail() {
        use thegn_svc::git::BranchMeta;
        let mut row = crate::sidebar::SidebarRow::base(RowKind::Worktree, 1, "feature", "repo");
        row.branch_meta = Some(BranchMeta {
            ahead_base: Some(5),
            behind_base: Some(2),
            dirty_files: Some(3),
            last_commit_unix: Some(0),
            last_subject: Some("ascii subject".into()),
            last_author: None,
            stash: None,
        });
        let display = SidebarDisplay {
            show_behind_base: true,
            detail_when: thegn_core::config::DetailWhen::Always,
            ..SidebarDisplay::default()
        };
        crate::caps::test_override::with_unicode(thegn_core::termcaps::UnicodeLevel::Ascii, || {
            for cols in [48, 24] {
                let mut mq_geometry = None;
                let lines = compose_row_lines(
                    &row,
                    None,
                    None,
                    false,
                    true,
                    true,
                    None,
                    None,
                    cols,
                    &mut mq_geometry,
                    &display,
                    0,
                );
                for line in lines {
                    let segs = match line {
                        crate::seg::Line::Segs(segs) => segs,
                        crate::seg::Line::Split { l, r }
                        | crate::seg::Line::SplitMinLeft { l, r, .. } => {
                            l.into_iter().chain(r).collect()
                        }
                        crate::seg::Line::Blank => Vec::new(),
                        _ => Vec::new(),
                    };
                    assert!(
                        segs.iter().all(|segment| segment.text.is_ascii()),
                        "cols={cols}: {segs:?}"
                    );
                }
            }
        });
    }

    #[test]
    fn custom_badge_template() {
        use thegn_svc::git::BranchMeta;
        let mut row = crate::sidebar::SidebarRow::base(RowKind::Worktree, 1, "feature", "repo");
        row.branch_meta = Some(BranchMeta {
            ahead_base: Some(3),
            ..BranchMeta::default()
        });
        let display = SidebarDisplay {
            commit_badge: "#{n}".into(),
            ..SidebarDisplay::default()
        };
        let line = compose_row_lines(
            &row, None, None, false, false, true, None, None, 40, &mut None, &display, 0,
        );
        let text = line
            .into_iter()
            .flat_map(|line| match line {
                crate::seg::Line::Segs(segs) => segs,
                crate::seg::Line::SplitMinLeft { l, r, .. } => l.into_iter().chain(r).collect(),
                _ => Vec::new(),
            })
            .map(|segment| segment.text)
            .collect::<String>();
        assert!(text.contains("#3"), "{text:?}");
    }

    /// The mode chip names the sidebar mode and the runtime detail state,
    /// left of `layout`.
    #[test]
    fn mode_chip_names_the_detail_state_left_of_the_layout_chip() {
        use thegn_core::config::FocusDetail;
        use unicode_width::UnicodeWidthStr;
        let dot = crate::caps::active_glyphs().middot;
        for (detail, word) in [
            (FocusDetail::Cursor, "focus"),
            (FocusDetail::All, "always"),
            (FocusDetail::Off, "never"),
        ] {
            let mut m = FrameModel::default();
            m.sidebar_display.focus_detail = detail;
            let chips = header_chips(&m, chip_rect(60));
            let (label, mx, mcols) = chips.mode.expect("mode chip fits at 60 cols");
            assert_eq!(label, format!("full{dot}{word}"));
            assert_eq!(mcols, label.width());
            let (_, lx, _) = chips.layout.expect("layout chip fits at 60 cols");
            assert_eq!(mx + mcols + CHIP_GAP, lx, "painted left of `layout`");
            assert!(mx > " WORKSPACES".len());
        }
    }

    /// The mode chip is the first thing to give way: the full word, then its
    /// one-cell glyph, before the layout or sort chips lose anything.
    #[test]
    fn mode_chip_drops_first_on_a_narrow_header() {
        use thegn_core::config::FocusDetail;
        use unicode_width::UnicodeWidthStr;
        let mut m = FrameModel::default();
        m.sidebar_display.focus_detail = FocusDetail::Off; // "full·never" = 10
        let sort = m.sidebar_sort.as_str().width() + 1; // label + trailing space
        // 11 + 1 + 10 + 2 + "grouped" (7) + 2 + sort
        let full = 12 + 10 + 2 + 7 + 2 + sort;
        let c = header_chips(&m, chip_rect(full));
        assert_eq!(c.mode.unwrap().2, 10);
        // One short: the bare word `full` stands in for `full·never`.
        let c = header_chips(&m, chip_rect(full - 1));
        let (word, _, wcols) = c.mode.expect("the bare word still fits");
        assert_eq!(word, "full");
        assert_eq!(wcols, 4);
        assert!(c.layout.is_some() && c.sort.is_some());
        // 11 + 1 + 4 + 2 + 7 + 2 + sort: below that the chip is gone, while
        // the layout and sort chips are still whole.
        let word_tier = 12 + 4 + 2 + 7 + 2 + sort;
        let c = header_chips(&m, chip_rect(word_tier - 1));
        assert!(c.mode.is_none());
        assert_eq!(c.layout.unwrap().0, "grouped");
        assert!(c.sort.is_some());
    }

    #[test]
    fn detail_tree_lead_puts_the_guide_under_the_connector() {
        let gl = crate::caps::active_glyphs();
        // depth 1: 4 cols of gutter, the guide, 2 cols of pad.
        let (lead, cols) = detail_tree_lead(1, false, 0);
        assert_eq!(cols, 8);
        assert_eq!(lead.len(), 3);
        assert_eq!(lead[0].text, " ".repeat(4));
        assert_eq!(lead[1].text, format!("{} ", gl.tree_pipe));
        assert_eq!(lead[1].fg, crate::seg::Tok::Slot(S::Ghost2));
        // Last child: blank under the corner connector.
        let (lead, cols) = detail_tree_lead(1, true, 0);
        assert_eq!(cols, 8);
        assert_eq!(lead[1].text, "  ");
        // Folder child: one more indent step.
        let (lead, cols) = detail_tree_lead(2, false, 0);
        assert_eq!(cols, 10);
        assert_eq!(lead[0].text, " ".repeat(6));
    }

    /// Three worktrees under one workspace with detail on: build, paint, and
    /// return the surface plus the frame so tests read the detail lines.
    fn guide_fixture(depths: &[u8]) -> (Surface, SidebarFrame) {
        use crate::sidebar::SidebarRow;
        let mut rows = vec![SidebarRow::base(RowKind::Workspace, 0, "ws", "ws")];
        for (i, d) in depths.iter().enumerate() {
            let mut row = SidebarRow::base(RowKind::Worktree, *d, format!("feat-{i}"), "ws");
            row.worktree_path = Some(format!("/w/feat-{i}"));
            row.disk_bytes = Some(1024);
            rows.push(row);
        }
        let mut model = FrameModel {
            sidebar_rows: rows,
            ..FrameModel::default()
        };
        for i in 0..depths.len() {
            model
                .sidebar_window_titles
                .insert(format!("/w/feat-{i}"), format!("title {i}"));
        }
        model.sidebar_display = SidebarDisplay {
            focus_detail: thegn_core::config::FocusDetail::All,
            detail_when: thegn_core::config::DetailWhen::Always,
            detail_branch: true,
            ..SidebarDisplay::default()
        };
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 40,
            rows: 30,
        };
        let mut s = Surface::new(40, 30);
        draw_sidebar(&mut s, rect, &model);
        (s, build_sidebar(&model, rect, 0))
    }

    fn guide_cell(
        s: &mut Surface,
        frame: &SidebarFrame,
        idx: usize,
        x: usize,
    ) -> (String, ColorAttribute) {
        let p = frame
            .rows
            .iter()
            .find(|p| p.visible_index == idx)
            .expect("row painted");
        assert!(p.height >= 2, "row {idx} must carry a detail line");
        let cell = &s.screen_cells()[p.y + p.height - 1][x];
        (cell.str().to_string(), cell.attrs().foreground())
    }

    #[test]
    fn detail_line_continues_the_guide_under_each_connector() {
        let (mut s, frame) = guide_fixture(&[1, 1, 1]);
        let pipe = crate::caps::active_glyphs().tree_pipe;
        for idx in [1, 2] {
            let (t, fg) = guide_cell(&mut s, &frame, idx, 4);
            assert_eq!(t, pipe, "row {idx}");
            assert_eq!(fg, col(S::Ghost2), "row {idx}");
        }
        let (t, _) = guide_cell(&mut s, &frame, 3, 4);
        assert_eq!(t.trim(), "", "last row is blank under the corner connector");
    }

    #[test]
    fn detail_line_guide_is_a_pipe_under_the_ascii_glyph_set() {
        use thegn_core::termcaps::UnicodeLevel;
        crate::caps::test_override::with_unicode(UnicodeLevel::Ascii, || {
            let (mut s, frame) = guide_fixture(&[1, 1, 1]);
            let (t, _) = guide_cell(&mut s, &frame, 1, 4);
            assert_eq!(t, "|");
        });
    }

    #[test]
    fn detail_line_guide_follows_a_depth_two_row() {
        let (mut s, frame) = guide_fixture(&[1, 2, 2, 1]);
        let pipe = crate::caps::active_glyphs().tree_pipe;
        let (t, _) = guide_cell(&mut s, &frame, 2, 4 + 2);
        assert_eq!(t, pipe);
        // The depth-1 sibling after the two children keeps the level-1 guide
        // running through them (b164: continuous ancestor guides).
        let (t, _) = guide_cell(&mut s, &frame, 2, 4);
        assert_eq!(t, pipe);
        // The last child's own column is blank under its corner; the
        // ancestor guide still runs.
        let (t, _) = guide_cell(&mut s, &frame, 3, 4 + 2);
        assert_eq!(t.trim(), "");
        let (t, _) = guide_cell(&mut s, &frame, 3, 4);
        assert_eq!(t, pipe);
    }

    #[test]
    fn detail_line_guide_stops_when_no_shallower_sibling_follows() {
        // No depth-1 row after the children: nothing to continue into.
        let (mut s, frame) = guide_fixture(&[1, 2, 2]);
        let (t, _) = guide_cell(&mut s, &frame, 2, 4);
        assert_eq!(t.trim(), "");
    }

    #[test]
    fn cursor_bar_spans_both_lines_of_a_two_line_row() {
        use crate::sidebar::SidebarRow;
        let model = FrameModel {
            sidebar_rows: vec![
                SidebarRow::base(RowKind::Workspace, 0, "ws", "ws"),
                SidebarRow {
                    folder_gone: false,
                    disk_bytes: Some(1024),
                    ..SidebarRow::base(RowKind::Worktree, 1, "feat-0", "ws")
                },
                SidebarRow {
                    folder_gone: false,
                    disk_bytes: Some(1024),
                    ..SidebarRow::base(RowKind::Worktree, 1, "feat-1", "ws")
                },
            ],
            sidebar_selected: 1,
            sidebar_display: SidebarDisplay {
                focus_detail: thegn_core::config::FocusDetail::All,
                detail_when: thegn_core::config::DetailWhen::Always,
                detail_branch: true,
                ..SidebarDisplay::default()
            },
            ..FrameModel::default()
        };
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 40,
            rows: 30,
        };
        let mut s = Surface::new(40, 30);
        draw_sidebar(&mut s, rect, &model);
        let frame = build_sidebar(&model, rect, 0);
        let p = frame.rows.iter().find(|p| p.visible_index == 1).unwrap();
        assert!(p.cursor_bar && p.height - p.lead_gap >= 2);
        let bar = crate::caps::active_glyphs().half_block_r;
        for dy in p.lead_gap..p.height {
            assert_eq!(s.screen_cells()[p.y + dy][0].str(), bar, "dy {dy}");
        }
    }

    /// The mode chip paints in the dim slot, at the geometry `header_chips`
    /// reports.
    #[test]
    fn mode_chip_paints_in_the_dim_slot() {
        let model = FrameModel::default();
        let rect = chip_rect(60);
        let (label, x, _) = header_chips(&model, rect).mode.expect("fits at 60");
        let mut s = Surface::new(60, 40);
        draw_sidebar(&mut s, rect, &model);
        let cell = &s.screen_cells()[rect.y][x];
        assert_eq!(cell.str(), &label[..1]);
        assert_eq!(cell.attrs().foreground(), col(S::Dim));
    }

    #[test]
    fn mode_chip_yields_the_header_row_to_the_rail_and_the_filter() {
        for m in [
            FrameModel {
                sidebar_rail: true,
                ..Default::default()
            },
            FrameModel {
                sidebar_filter: "wt".into(),
                ..Default::default()
            },
        ] {
            assert!(header_chips(&m, chip_rect(60)).mode.is_none());
        }
    }

    /// The rail's row 0 carries the rail-mode glyph in both glyph sets, and
    /// its first entry is painted on row 1.
    #[test]
    fn rail_paints_the_mode_glyph_on_row_zero() {
        use crate::sidebar::SidebarRow;
        use thegn_core::termcaps::UnicodeLevel;
        for level in [UnicodeLevel::Full, UnicodeLevel::Ascii] {
            crate::caps::test_override::with_unicode(level, || {
                let model = FrameModel {
                    sidebar_rows: vec![SidebarRow::base(RowKind::Workspace, 0, "alpha", "alpha")],
                    sidebar_rail: true,
                    ..Default::default()
                };
                let rect = Rect {
                    x: 0,
                    y: 0,
                    cols: 4,
                    rows: 4,
                };
                let mut s = Surface::new(4, 4);
                draw_sidebar(&mut s, rect, &model);
                let text = s.screen_chars_to_string();
                let lines: Vec<&str> = text.lines().collect();
                let glyph = crate::caps::active_glyphs().sidebar_mode_rail;
                assert!(lines[0].contains(glyph), "{level:?}: {lines:?}");
                assert!(lines[1].contains('a'), "{level:?}: {lines:?}");
                let frame = build_sidebar(&model, rect, 0);
                assert_eq!(frame.rows[0].y, rect.y + 1);
            });
        }
    }

    /// The "show more" row paints in the focus colour at its child depth,
    /// and the rail keeps a cell for it.
    #[test]
    fn show_more_row_reads_as_a_focus_toned_control() {
        use crate::seg::{Line, Tok};
        use crate::sidebar::SidebarRow;
        let row = SidebarRow {
            folder_gone: false,
            pin_key: crate::sidebar::show_more_key("alpha"),
            collapsed: true,
            child_count: 4,
            ..SidebarRow::base(RowKind::ShowMore, 1, "", "alpha")
        };
        let model = FrameModel {
            sidebar_rows: vec![
                SidebarRow::base(RowKind::Workspace, 0, "alpha", "alpha"),
                row.clone(),
            ],
            ..Default::default()
        };
        let frame = build_sidebar(
            &model,
            Rect {
                x: 0,
                y: 0,
                cols: 30,
                rows: 10,
            },
            0,
        );
        let placed = frame.rows.iter().find(|p| p.visible_index == 1).unwrap();
        let Line::Segs(segs) = &placed.lines[0] else {
            panic!("the show-more row is one plain line")
        };
        let label = segs.iter().find(|s| s.text.contains("show")).unwrap();
        assert_eq!(label.fg, Tok::Slot(S::Focus));
        assert!(label.text.ends_with("show 4 more"), "{:?}", label.text);
        let lead: usize = segs
            .iter()
            .take_while(|s| !s.text.contains("show"))
            .map(|s| crate::seg::seg_width(std::slice::from_ref(s)))
            .sum();
        assert_eq!(lead, 6, "aligned with a depth-1 row's label");
    }

    // ---- b164 lane 4: continuous guides, tone ladder, batch rows ----

    #[test]
    fn ancestor_guides_table() {
        // (depths, expected guide bits per row). Bit k-1 = a later row at
        // depth k follows before anything shallower than k.
        let cases: &[(&[u8], &[u8])] = &[
            (&[], &[]),
            (&[0, 1, 1, 1], &[1, 1, 1, 0]),
            // Children of the middle row carry the level-1 guide to the
            // following depth-1 sibling (bit 0) and their own run (bit 1).
            (&[0, 1, 2, 2, 1], &[1, 3, 3, 1, 0]),
            // No later depth-1 row: the children carry no level-1 bit.
            (&[0, 1, 2, 2], &[1, 2, 2, 0]),
            // Depth 0 resets: the next project's rows do not leak upward.
            (&[0, 1, 2, 0, 1], &[1, 2, 0, 1, 0]),
            // Three levels.
            (&[1, 2, 3, 2, 1], &[3, 7, 3, 1, 0]),
            // A shallower row steps the tree above deeper levels.
            (&[2, 1, 2], &[1, 2, 0]),
        ];
        for (depths, want) in cases {
            assert_eq!(&ancestor_guides(depths), want, "depths {depths:?}");
        }
    }

    /// ws, wt (detail), wt (no detail), open batch, 2 members, wt, ShowMore.
    fn continuous_guide_model() -> FrameModel {
        use crate::sidebar::{SidebarRow, fold::GroupStats};
        let mut detail = SidebarRow::base(RowKind::Worktree, 1, "feat-a", "ws");
        detail.worktree_path = Some("/w/feat-a".into());
        let plain = SidebarRow::base(RowKind::Worktree, 1, "feat-b", "ws");
        let batch = SidebarRow {
            folder_gone: false,
            collapsed: false,
            child_count: 2,
            group_stats: Some(GroupStats {
                lanes: 2,
                ..GroupStats::default()
            }),
            ..SidebarRow::base(RowKind::BatchGroup, 1, "b161", "ws")
        };
        let member = |name: &str| SidebarRow {
            folder_gone: false,
            batch_prefix: Some("tg/b161-".into()),
            ..SidebarRow::base(RowKind::Worktree, 2, format!("tg/b161-{name}"), "ws")
        };
        let more = SidebarRow {
            folder_gone: false,
            pin_key: crate::sidebar::show_more_key("ws"),
            collapsed: true,
            child_count: 3,
            ..SidebarRow::base(RowKind::ShowMore, 1, "", "ws")
        };
        let mut model = FrameModel {
            sidebar_rows: vec![
                SidebarRow::base(RowKind::Workspace, 0, "ws", "ws"),
                detail,
                plain,
                batch,
                member("spine"),
                member("view"),
                SidebarRow::base(RowKind::Worktree, 1, "feat-c", "ws"),
                more,
            ],
            sidebar_selected: 1,
            sidebar_focused: true,
            ..FrameModel::default()
        };
        // A window title that differs from the branch keeps the cursor row's
        // detail line (the branch) from echoing the title away.
        model
            .sidebar_window_titles
            .insert("/w/feat-a".into(), "agent at work".into());
        model.sidebar_display = SidebarDisplay {
            focus_detail: thegn_core::config::FocusDetail::Cursor,
            detail_when: thegn_core::config::DetailWhen::Always,
            detail_branch: true,
            ..SidebarDisplay::default()
        };
        model
    }

    /// The column-4 cell of every painted line from the first child to the
    /// ShowMore row, plus that ShowMore cell.
    fn guide_column(model: &FrameModel) -> (Vec<String>, String) {
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 40,
            rows: 30,
        };
        let mut s = Surface::new(40, 30);
        draw_sidebar(&mut s, rect, model);
        let frame = build_sidebar(model, rect, 0);
        let cells = s.screen_cells();
        let mut col4 = Vec::new();
        let mut show_more = String::new();
        for p in frame
            .rows
            .iter()
            .filter(|p| (1..=7).contains(&p.visible_index))
        {
            for dy in p.lead_gap..p.height {
                col4.push(cells[p.y + dy][4].str().to_string());
            }
            if p.visible_index == 7 {
                show_more = cells[p.y + p.lead_gap][4].str().to_string();
            }
        }
        (col4, show_more)
    }

    #[test]
    fn the_guide_is_continuous_through_one_and_two_line_rows_and_an_open_batch() {
        let model = continuous_guide_model();
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 40,
            rows: 30,
        };
        let heights = sidebar_geom(&model, rect).heights;
        assert_eq!(heights[1], 2, "the cursor row carries a detail line");
        assert_eq!(heights[2], 1, "the next row is one line");
        let (col4, show_more) = guide_column(&model);
        assert!(col4.len() >= 8, "{col4:?}");
        for (i, c) in col4.iter().enumerate() {
            assert!(!c.trim().is_empty(), "line {i} breaks the guide: {col4:?}");
        }
        assert_eq!(show_more, crate::caps::active_glyphs().tree_corner);
    }

    #[test]
    fn the_last_open_batch_closes_with_a_corner() {
        use crate::sidebar::{SidebarRow, fold::GroupStats};
        let batch = SidebarRow {
            folder_gone: false,
            collapsed: false,
            child_count: 2,
            group_stats: Some(GroupStats {
                lanes: 2,
                ..GroupStats::default()
            }),
            ..SidebarRow::base(RowKind::BatchGroup, 1, "b161", "ws")
        };
        let member = |name: &str| SidebarRow {
            folder_gone: false,
            batch_prefix: Some("tg/b161-".into()),
            ..SidebarRow::base(RowKind::Worktree, 2, format!("tg/b161-{name}"), "ws")
        };
        let model = FrameModel {
            sidebar_rows: vec![
                SidebarRow::base(RowKind::Workspace, 0, "ws", "ws"),
                SidebarRow::base(RowKind::Worktree, 1, "feat-a", "ws"),
                batch,
                member("spine"),
                member("view"),
            ],
            ..FrameModel::default()
        };
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 40,
            rows: 30,
        };
        let mut s = Surface::new(40, 30);
        draw_sidebar(&mut s, rect, &model);
        let frame = build_sidebar(&model, rect, 0);
        let p = frame
            .rows
            .iter()
            .find(|p| p.visible_index == 2)
            .expect("batch row painted");
        let cell = s.screen_cells()[p.y + p.lead_gap][4].str().to_string();
        assert_eq!(cell, crate::caps::active_glyphs().tree_corner);
    }

    #[test]
    fn the_guide_is_continuous_through_one_and_two_line_rows_and_an_open_batch_under_the_ascii_glyph_set()
     {
        use thegn_core::termcaps::UnicodeLevel;
        crate::caps::test_override::with_unicode(UnicodeLevel::Ascii, || {
            let (col4, show_more) = guide_column(&continuous_guide_model());
            for (i, c) in col4.iter().enumerate() {
                assert!(c == "|" || c == "+", "line {i}: {col4:?}");
            }
            assert_eq!(show_more, "+");
        });
    }

    #[test]
    fn name_tone_ladder() {
        use crate::seg::Tok;
        use crate::sidebar::{ActivityState, SidebarRow};
        use thegn_core::attention::AttentionTier;
        use thegn_core::config::SidebarEmphasis as E;
        let row = |activity: ActivityState| SidebarRow {
            folder_gone: false,
            activity,
            ..SidebarRow::base(RowKind::Worktree, 1, "wt", "ws")
        };
        // Active worktree: Focus, whatever else holds.
        let mut active = row(ActivityState::Failed);
        active.active = true;
        assert_eq!(
            name_tone(&active, false, E::Attention),
            (Tok::Slot(S::Focus), false)
        );
        active.folder_gone = true;
        assert_eq!(
            name_tone(&active, true, E::Attention),
            (Tok::Slot(S::Ghost), false)
        );
        // Needs you: blocked attention or a failed bring-up.
        let mut blocked = row(ActivityState::Waiting);
        blocked.attention = Some(thegn_core::attention::AttentionScore {
            tier: AttentionTier::Blocked,
            ..Default::default()
        });
        assert_eq!(
            name_tone(&blocked, false, E::Attention),
            (Tok::Slot(S::Text), true)
        );
        assert_eq!(
            name_tone(&row(ActivityState::Failed), false, E::Attention),
            (Tok::Slot(S::Text), true)
        );
        // Working, building, finished-unread, or the cursor row.
        for state in [
            ActivityState::Active,
            ActivityState::Loading,
            ActivityState::Waiting,
        ] {
            assert_eq!(
                name_tone(&row(state), false, E::Attention),
                (Tok::Slot(S::Text), false),
                "{state:?}"
            );
        }
        assert_eq!(
            name_tone(&row(ActivityState::None), true, E::Attention),
            (Tok::Slot(S::Text), false)
        );
        // Seen or idle.
        for state in [ActivityState::Read, ActivityState::None] {
            assert_eq!(
                name_tone(&row(state), false, E::Attention),
                (Tok::Slot(S::Dim), false),
                "{state:?}"
            );
        }
    }

    #[test]
    fn emphasis_modes_explain_each_signal() {
        use crate::sidebar::{ActivityState as A, SidebarRow};
        use thegn_core::attention::{AttentionReason as R, AttentionScore, AttentionTier as T};
        use thegn_core::config::SidebarEmphasis as M;
        let row = |activity| SidebarRow {
            folder_gone: false,
            has_agent: true,
            activity,
            ..SidebarRow::base(RowKind::Worktree, 1, "wt", "ws")
        };
        let signals = [
            (
                {
                    let mut r = row(A::Waiting);
                    r.attention = Some(AttentionScore {
                        tier: T::Waiting,
                        reason: R::AgentWaiting,
                        ..Default::default()
                    });
                    r
                },
                [Some("agent ready"), None, Some("agent ready")],
            ),
            (
                {
                    let mut r = row(A::None);
                    r.attention = Some(AttentionScore {
                        tier: T::Waiting,
                        reason: R::AgentDone,
                        ..Default::default()
                    });
                    r
                },
                [Some("agent ready"), None, Some("agent done")],
            ),
            (
                {
                    let mut r = row(A::Read);
                    r.attention = Some(AttentionScore {
                        tier: T::Waiting,
                        reason: R::AgentDone,
                        ..Default::default()
                    });
                    r
                },
                [None, None, None],
            ),
            (
                {
                    let mut r = row(A::Read);
                    r.attention = Some(AttentionScore {
                        tier: T::Blocked,
                        reason: R::AgentNeedsInput,
                        ..Default::default()
                    });
                    r
                },
                [None, Some("agent needs input"), None],
            ),
            (
                {
                    let mut r = row(A::Read);
                    r.attention = Some(AttentionScore {
                        tier: T::Blocked,
                        reason: R::QueueNeedsHuman,
                        ..Default::default()
                    });
                    r
                },
                [None, Some("merge queue needs you"), None],
            ),
            (
                {
                    let mut r = row(A::Read);
                    r.attention = Some(AttentionScore {
                        tier: T::Blocked,
                        reason: R::GateError,
                        ..Default::default()
                    });
                    r
                },
                [None, Some("merge gate could not run"), None],
            ),
            (
                {
                    let mut r = row(A::Waiting);
                    r.attention = Some(AttentionScore {
                        tier: T::Blocked,
                        reason: R::GateError,
                        ..Default::default()
                    });
                    r
                },
                [
                    Some("agent ready"),
                    Some("merge gate could not run"),
                    Some("agent ready"),
                ],
            ),
            (
                {
                    let mut r = row(A::Active);
                    r.attention = Some(AttentionScore {
                        tier: T::Waiting,
                        reason: R::AgentDone,
                        ..Default::default()
                    });
                    r
                },
                [None, None, Some("activity")],
            ),
            (
                {
                    let mut r = row(A::Waiting);
                    r.has_agent = false;
                    r
                },
                [None, None, None],
            ),
            (
                row(A::Failed),
                [None, Some("bring-up failed"), Some("bring-up failed")],
            ),
            (row(A::Active), [None, None, Some("activity")]),
            (row(A::None), [None, None, None]),
        ];
        for (r, expected) in signals {
            let decisions = [
                emphasis_reason(&r, M::Ready),
                emphasis_reason(&r, M::Attention),
                emphasis_reason(&r, M::Activity),
                emphasis_reason(&r, M::Off),
            ];
            assert_eq!(decisions[0], expected[0]);
            assert_eq!(decisions[1], expected[1]);
            assert_eq!(decisions[2], expected[2]);
            assert_eq!(decisions[3], None);
            for (mode, reason) in [
                (M::Ready, expected[0]),
                (M::Attention, expected[1]),
                (M::Activity, expected[2]),
                (M::Off, None),
            ] {
                assert_eq!(name_tone(&r, false, mode).1, reason.is_some());
            }
        }
    }

    #[test]
    fn build_sidebar_keeps_emphasis_reason_with_and_without_detail() {
        use crate::sidebar::{ActivityState, SidebarRow};
        use thegn_core::attention::{AttentionReason, AttentionScore, AttentionTier};

        for with_detail in [false, true] {
            // Unread: the default `ready` emphasis drops a request the user
            // has already read, so the reason only shows for a waiting agent.
            let row = SidebarRow {
                folder_gone: false,
                activity: ActivityState::Waiting,
                has_agent: true,
                branch: with_detail.then(|| "topic".to_string()),
                branch_meta: with_detail.then_some(thegn_svc::git::BranchMeta {
                    dirty_files: Some(1),
                    ..Default::default()
                }),
                attention: Some(AttentionScore {
                    tier: AttentionTier::Blocked,
                    reason: AttentionReason::AgentNeedsInput,
                    ..Default::default()
                }),
                ..SidebarRow::base(RowKind::Worktree, 1, "topic", "ws")
            };
            let model = FrameModel {
                sidebar_rows: vec![row],
                sidebar_selected: 0,
                sidebar_focused: true,
                sidebar_display: SidebarDisplay {
                    focus_detail: thegn_core::config::FocusDetail::All,
                    detail_when: thegn_core::config::DetailWhen::Focused,
                    detail_branch: with_detail,
                    ..SidebarDisplay::default()
                },
                ..FrameModel::default()
            };
            let frame = build_sidebar(
                &model,
                Rect {
                    x: 0,
                    y: 0,
                    cols: 60,
                    rows: 12,
                },
                0,
            );
            let placement = frame
                .rows
                .iter()
                .find(|row| row.visible_index == 0)
                .unwrap();
            assert_eq!(placement.height, if with_detail { 2 } else { 1 });
            assert!(line_text(&placement.lines).contains("needs input"));
        }
    }

    fn line_text(lines: &[crate::seg::Line]) -> String {
        lines
            .iter()
            .flat_map(|line| match line {
                crate::seg::Line::Segs(segs) => segs.clone(),
                crate::seg::Line::Split { l, r } | crate::seg::Line::SplitMinLeft { l, r, .. } => {
                    l.iter().chain(r).cloned().collect()
                }
                _ => Vec::new(),
            })
            .map(|segment| segment.text)
            .collect()
    }

    #[test]
    fn batch_members_hide_the_shared_prefix() {
        assert_eq!(
            shown_name("tg/b161-b161-spine", Some("tg/b161-b161-")),
            "spine"
        );
        // Nothing left after the prefix, or no match: the full label.
        assert_eq!(shown_name("tg/b161-", Some("tg/b161-")), "tg/b161-");
        assert_eq!(
            shown_name("tg/hardy-onyx", Some("tg/b161-")),
            "tg/hardy-onyx"
        );
        assert_eq!(shown_name("main", None), "main");
        let row = crate::sidebar::SidebarRow {
            folder_gone: false,
            batch_prefix: Some("tg/b161-b161-".into()),
            ..crate::sidebar::SidebarRow::base(RowKind::Worktree, 2, "tg/b161-b161-spine", "ws")
        };
        let lines = compose_row_lines(
            &row,
            None,
            None,
            false,
            false,
            true,
            None,
            None,
            40,
            &mut None,
            &SidebarDisplay::default(),
            0,
        );
        let text = line_text(&lines);
        assert!(text.contains("spine"), "{text:?}");
        assert!(!text.contains("b161"), "{text:?}");
    }

    fn batch_row(stats: crate::sidebar::fold::GroupStats) -> crate::sidebar::SidebarRow {
        crate::sidebar::SidebarRow {
            folder_gone: false,
            collapsed: true,
            child_count: stats.lanes,
            group_stats: Some(stats),
            ..crate::sidebar::SidebarRow::base(RowKind::BatchGroup, 1, "b161", "ws")
        }
    }

    fn batch_line_at(row: crate::sidebar::SidebarRow, cols: usize) -> (String, FrameModel) {
        let model = FrameModel {
            sidebar_rows: vec![
                crate::sidebar::SidebarRow::base(RowKind::Workspace, 0, "ws", "ws"),
                row,
            ],
            ..FrameModel::default()
        };
        let rect = Rect {
            x: 0,
            y: 0,
            cols,
            rows: 12,
        };
        let mut s = Surface::new(cols, 12);
        draw_sidebar(&mut s, rect, &model);
        let frame = build_sidebar(&model, rect, 0);
        let p = frame.rows.iter().find(|p| p.visible_index == 1).unwrap();
        let text = s.screen_chars_to_string();
        let line = text.lines().nth(p.y + p.lead_gap).unwrap().to_string();
        (line, model)
    }

    #[test]
    fn batch_row_reads_label_count_and_states_at_40_cols() {
        use crate::sidebar::{ActivityState, fold::GroupStats};
        let gl = crate::caps::active_glyphs();
        let stats = GroupStats {
            lanes: 5,
            active: 2,
            done: 1,
            blocked: 1,
            marker: ActivityState::Waiting,
            marker_blocked: true,
        };
        let (line, model) = batch_line_at(batch_row(stats), 40);
        assert!(line.contains("b161 (5)"), "{line:?}");
        assert!(line.contains("1 needs you"), "{line:?}");
        assert!(
            !line.contains(gl.ellipsis),
            "nothing clipped mid-word: {line:?}"
        );
        // The caret sits where the hit model says it does.
        let hits = hit_rows(
            &model,
            Rect {
                x: 0,
                y: 0,
                cols: 40,
                rows: 12,
            },
        );
        let caret_x = hits.iter().find(|h| h.visible_index == 1).unwrap().caret_x;
        let caret_x = caret_x.expect("batch rows advertise a caret");
        let caret: String = line.chars().skip(caret_x).take(1).collect();
        assert_eq!(caret, gl.caret_closed);
        // Several blocked: the plural, and the right cluster in priority order.
        let wide = GroupStats {
            blocked: 2,
            ..stats
        };
        let (line, _) = batch_line_at(batch_row(wide), 60);
        let needs = line.find("2 need you").expect("plural");
        let active = line.find("2 active").expect("active part at 60 cols");
        let done = line.find("1 done").expect("done part at 60 cols");
        assert!(needs < active && active < done, "{line:?}");
        assert!(line.contains(gl.middot), "{line:?}");
    }

    #[test]
    fn batch_row_right_cluster_drops_whole_parts_from_the_right() {
        use crate::sidebar::fold::GroupStats;
        let stats = GroupStats {
            lanes: 4,
            active: 2,
            done: 1,
            blocked: 1,
            ..GroupStats::default()
        };
        let text = |avail| -> String {
            batch_right_cluster(&stats, avail)
                .into_iter()
                .map(|s| s.text)
                .collect()
        };
        assert_eq!(text(9), "");
        assert_eq!(text(11), "1 needs you");
        assert_eq!(text(21), "1 needs you");
        assert!(text(22).ends_with("2 active"));
        assert!(text(40).ends_with("1 done"));
        let first = &batch_right_cluster(&stats, 40)[0];
        assert!(first.bold);
        assert_eq!(first.fg, crate::seg::Tok::Slot(S::ActivityWaiting));
    }

    #[test]
    fn batch_row_survives_ascii_and_has_no_color_literal() {
        use crate::sidebar::{ActivityState, fold::GroupStats};
        use thegn_core::termcaps::UnicodeLevel;
        let row = batch_row(GroupStats {
            lanes: 3,
            active: 1,
            done: 1,
            blocked: 1,
            marker: ActivityState::Active,
            marker_blocked: false,
        });
        for level in [UnicodeLevel::Full, UnicodeLevel::Ascii] {
            crate::caps::test_override::with_unicode(level, || {
                for cols in [24, 40, 60] {
                    let mut lines = compose_row_lines(
                        &row,
                        None,
                        None,
                        false,
                        false,
                        false,
                        None,
                        None,
                        cols,
                        &mut None,
                        &SidebarDisplay::default(),
                        1,
                    );
                    lines.push(compose_rail_line(&row));
                    for line in &lines {
                        let segs: Vec<crate::seg::Seg> = match line {
                            crate::seg::Line::Segs(segs) => segs.clone(),
                            crate::seg::Line::Split { l, r }
                            | crate::seg::Line::SplitMinLeft { l, r, .. } => {
                                l.iter().chain(r).cloned().collect()
                            }
                            _ => Vec::new(),
                        };
                        for segment in &segs {
                            assert!(
                                // By variant name, so this file names no colour literal.
                                !format!("{:?}", segment.fg).starts_with("Rgb"),
                                "{segment:?}"
                            );
                            if matches!(level, UnicodeLevel::Ascii) {
                                assert!(segment.text.is_ascii(), "{level:?} {cols}: {segs:?}");
                            }
                        }
                    }
                }
            });
        }
    }

    #[test]
    fn pipeline_worktree_keeps_worktree_identity_in_rail_mode() {
        use crate::sidebar::SidebarRow;

        let mut row = SidebarRow::base(RowKind::PipelineWorktree, 3, "feature", "app");
        row.active = true;
        row.activity = crate::sidebar::ActivityState::Active;

        let line = compose_rail_line(&row);
        let text = match line {
            crate::seg::Line::Segs(segments) => segments
                .into_iter()
                .map(|segment| segment.text)
                .collect::<String>(),
            other => panic!("expected worktree rail line, got {other:?}"),
        };

        assert!(
            text.contains(crate::caps::active_glyphs().dot_filled),
            "{text:?}"
        );
        assert!(text.contains('f'), "{text:?}");
        assert!(
            !text.contains(crate::caps::active_glyphs().box_h),
            "{text:?}"
        );
    }

    #[test]
    fn heights_pass_agrees_with_compose_for_batch_and_echo_rows() {
        use crate::sidebar::{SidebarRow, fold::GroupStats};
        let echo = |label: &str| SidebarRow {
            folder_gone: false,
            // Branch equal to the title: the detail branch echoes it.
            branch: Some(label.to_string()),
            batch_prefix: Some("tg/b161-".into()),
            ..SidebarRow::base(RowKind::Worktree, 2, label, "ws")
        };
        let model = FrameModel {
            sidebar_rows: vec![
                SidebarRow::base(RowKind::Workspace, 0, "ws", "ws"),
                SidebarRow::base(RowKind::Worktree, 1, "solo", "ws"),
                SidebarRow {
                    folder_gone: false,
                    collapsed: false,
                    child_count: 2,
                    group_stats: Some(GroupStats {
                        lanes: 2,
                        active: 1,
                        ..GroupStats::default()
                    }),
                    ..SidebarRow::base(RowKind::BatchGroup, 1, "b161", "ws")
                },
                echo("tg/b161-spine"),
                echo("tg/b161-view"),
            ],
            sidebar_display: SidebarDisplay {
                focus_detail: thegn_core::config::FocusDetail::All,
                detail_when: thegn_core::config::DetailWhen::Always,
                detail_branch: true,
                ..SidebarDisplay::default()
            },
            ..FrameModel::default()
        };
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 40,
            rows: 30,
        };
        let heights = sidebar_geom(&model, rect).heights;
        // `build_sidebar` debug-asserts the lockstep per row; check it here
        // explicitly too.
        let frame = build_sidebar(&model, rect, 0);
        for p in &frame.rows {
            assert_eq!(
                p.lines.len().max(1),
                heights[p.visible_index],
                "row {}",
                p.visible_index
            );
        }
        assert_eq!(heights[2], 1, "a batch row is one line");
    }

    #[test]
    fn narrow_leaf_rows_drop_only_echoed_title_and_keep_dirty_status_geometry() {
        use crate::sidebar::{GitGlyphs, SidebarRow};
        use thegn_core::config::{DetailEntry, DetailField, DetailWhen};
        use thegn_svc::git::BranchMeta;

        let mut echo_only = SidebarRow::base(RowKind::Worktree, 1, "feature", "ws");
        echo_only.branch = Some("feature".into());
        echo_only.git = Some(GitGlyphs {
            dirty: true,
            ..GitGlyphs::default()
        });
        // A measured zero-file count leaves the Dirty detail field empty while
        // the title-line dirty marker (from the git glyphs) still shows.
        echo_only.branch_meta = Some(BranchMeta {
            dirty_files: Some(0),
            ..BranchMeta::default()
        });

        let mut distinct_subtitle = SidebarRow::base(RowKind::Worktree, 1, "feature", "ws");
        distinct_subtitle.branch = Some("feature/with-state".into());
        distinct_subtitle.git = echo_only.git;

        let mut essential_status = SidebarRow::base(RowKind::PipelineWorktree, 2, "feature", "ws");
        essential_status.branch = Some("feature".into());
        essential_status.git = echo_only.git;
        essential_status.branch_meta = Some(BranchMeta {
            dirty_files: Some(2),
            ..BranchMeta::default()
        });

        let model = FrameModel {
            sidebar_rows: vec![echo_only, distinct_subtitle, essential_status],
            sidebar_focused: true,
            sidebar_selected: 1,
            sidebar_display: SidebarDisplay {
                focus_detail: thegn_core::config::FocusDetail::All,
                detail_when: DetailWhen::Always,
                detail_fields: vec![
                    DetailEntry::Builtin(DetailField::Branch),
                    DetailEntry::Builtin(DetailField::Dirty),
                ],
                ..SidebarDisplay::default()
            },
            ..FrameModel::default()
        };
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 22,
            rows: 8,
        };

        let frame = build_sidebar(&model, rect, 0);
        let heights = sidebar_geom(&model, rect).heights;
        let hits = hit_rows(&model, rect);
        assert_eq!(frame.rows.len(), 3);
        assert_eq!(hits.len(), 3);
        assert_eq!(
            frame
                .rows
                .iter()
                .map(|row| row.lines.len())
                .collect::<Vec<_>>(),
            vec![1, 2, 2],
            "only the row with no remaining detail content loses its second line"
        );

        for (index, painted) in frame.rows.iter().enumerate() {
            assert_eq!(
                painted.lines.len(),
                heights[index],
                "row {index} line count"
            );
            assert_eq!(painted.height, heights[index], "row {index} paint clip");
            assert_eq!(hits[index].height, heights[index], "row {index} hit height");
            assert_eq!(hits[index].y, painted.y, "row {index} hit y");
        }
        assert!(
            frame.rows[1].cursor_bar,
            "the selected row remains selected"
        );

        let line_text = |line: &crate::seg::Line| -> String {
            match line {
                crate::seg::Line::Segs(segs) => segs.iter().map(|seg| seg.text.as_str()).collect(),
                crate::seg::Line::Split { l, r } => {
                    l.iter().chain(r).map(|seg| seg.text.as_str()).collect()
                }
                crate::seg::Line::SplitMinLeft { l, r, .. } => {
                    l.iter().chain(r).map(|seg| seg.text.as_str()).collect()
                }
                crate::seg::Line::Blank | crate::seg::Line::Fill { .. } => String::new(),
            }
        };
        let dirty_glyph = crate::caps::active_glyphs().dot_filled;
        assert!(
            line_text(&frame.rows[0].lines[0]).contains(dirty_glyph),
            "the essential dirty marker stays on the title line"
        );
        let distinct_detail = line_text(&frame.rows[1].lines[1]);
        assert!(
            distinct_detail.contains(dirty_glyph),
            "a distinct subtitle row keeps its second line with the dirty status: {distinct_detail:?}"
        );
        let status_detail = line_text(&frame.rows[2].lines[1]);
        assert!(
            status_detail.contains("2"),
            "dirty status detail remains: {status_detail:?}"
        );
        assert!(
            !status_detail.contains("feature"),
            "the repeated title is removed from the essential-status detail: {status_detail:?}"
        );
    }

    fn zone_ws(zone: Option<crate::sidebar::ZoneTag>) -> crate::sidebar::SidebarRow {
        let mut ws = crate::sidebar::SidebarRow::base(
            crate::sidebar::RowKind::Workspace,
            0,
            "alpha",
            "alpha",
        );
        ws.zone = zone;
        ws
    }

    fn zone_segs(ws: &crate::sidebar::SidebarRow, cols: usize) -> Vec<crate::seg::Seg> {
        use crate::seg::Line;
        let disp = SidebarDisplay::default();
        let lines = compose_row_lines(
            ws, None, None, false, false, true, None, None, cols, &mut None, &disp, 0,
        );
        match lines.into_iter().next().unwrap() {
            Line::Segs(s) => s,
            Line::Split { l, .. } => l,
            other => panic!("unexpected line {other:?}"),
        }
    }

    fn joined(segs: &[crate::seg::Seg]) -> String {
        segs.iter().map(|s| s.text.as_str()).collect()
    }

    #[test]
    fn zone_chip_shows_named_zone_and_nothing_when_unzoned() {
        use crate::sidebar::ZoneTag;
        let named = zone_ws(Some(ZoneTag::Named {
            name: "z1".into(),
            policy: true,
        }));
        let segs = zone_segs(&named, 60);
        assert!(joined(&segs).contains("zone z1"));
        assert!(
            segs.iter()
                .any(|s| s.text == "zone z1" && s.fg == crate::seg::Tok::Slot(S::Ghost))
        );
        assert!(!joined(&zone_segs(&zone_ws(None), 60)).contains("zone"));
    }

    #[test]
    fn zone_chip_unknown_and_unpoliced_states() {
        use crate::sidebar::ZoneTag;
        let unknown = zone_segs(&zone_ws(Some(ZoneTag::Unknown)), 60);
        assert!(
            unknown
                .iter()
                .any(|s| s.text == "zone ?" && s.fg == crate::seg::Tok::Slot(S::Faint))
        );
        let unpoliced = zone_segs(
            &zone_ws(Some(ZoneTag::Named {
                name: "z1".into(),
                policy: false,
            })),
            60,
        );
        assert!(
            unpoliced
                .iter()
                .any(|s| s.text == "zone z1 !" && s.fg == crate::seg::Tok::Hue(theme::Hue::Amber))
        );
    }

    #[test]
    fn zone_chip_name_is_escape_free_and_clipped() {
        use crate::sidebar::ZoneTag;
        let row = zone_ws(Some(ZoneTag::Named {
            name: "a\x1b]52;c;ZQ==\x07bbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
            policy: true,
        }));
        let text = joined(&zone_segs(&row, 80));
        assert!(!text.contains('\x1b') && !text.contains('\x07'));
        let chip = text.split("zone ").nth(1).unwrap();
        assert!(chip.chars().count() <= 16, "clipped: {chip:?}");
    }

    #[test]
    fn zone_chip_drops_before_the_label_clips_when_narrow() {
        use crate::sidebar::ZoneTag;
        let row = zone_ws(Some(ZoneTag::Named {
            name: "z1".into(),
            policy: true,
        }));
        assert!(joined(&zone_segs(&row, 60)).contains("zone z1"));
        let narrow = joined(&zone_segs(&row, 14));
        assert!(!narrow.contains("zone"), "chip dropped: {narrow:?}");
        assert!(narrow.contains("alpha"));
    }
}
