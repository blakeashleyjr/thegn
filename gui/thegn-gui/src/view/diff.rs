//! The git diff box: the action bar, the changed files, the selected hunk in
//! unified or side-by-side form, and the commit message editor.
//!
//! Geometry is `surfaces::geom::diff_areas` (also what the keys and the wheel
//! are computed against); rows come from `surfaces::diff::rows`.

use thegn_gfx::{Rect, TextStyle};

use super::surface::frame;
use crate::hit::Hit;
use crate::layout::inset;
use crate::surfaces::SurfaceHit;
use crate::surfaces::diff::{self, DiffFocus, DiffMode, DiffRow, DiffState, FileLoad, RowClass};
use crate::surfaces::diff_bar::{self, Env, Item, Weight};
use crate::surfaces::geom::{self, Geom};
use crate::surfaces::stale::{self, Stale};
use crate::ui::painter::Painter;
use crate::ui::tokens::{Roles, Tone, Type, radius, size, space};
use crate::ui::widgets::{ButtonKind, Control};

/// The subject length past which the counter warns.
const SUBJECT_LIMIT: usize = 72;

/// What the diff box needs from the app besides its own state.
pub(super) struct DiffCtx<'a> {
    /// A git operation running anywhere (the buttons are inert meanwhile).
    pub git_busy: Option<&'a str>,
    /// The worktree's git data is stale (since when, if known).
    pub stale: Option<Stale>,
    /// The wall clock the "as of" age is read against.
    pub now_ms: u64,
    /// The staged paths the panel reported (`None`: not known).
    pub staged: Option<Vec<String>>,
    pub git_index_v1: bool,
    pub git_discard_v1: bool,
}

impl<'a> DiffCtx<'a> {
    /// What the buttons are decided by (see [`diff_bar`]).
    fn env(&'a self) -> Env<'a> {
        Env {
            index_v1: self.git_index_v1,
            reviewed_discard: self.git_discard_v1,
            stale: self.stale.is_some(),
            git_busy: self.git_busy,
            staged: self.staged.as_deref(),
        }
    }
}

pub(super) fn paint(p: &mut Painter<'_>, g: &Geom, s: &DiffState, ctx: &DiffCtx<'_>) {
    let scale = p.tokens().scale;
    let areas = geom::diff_areas(g.body, scale);
    // An editor the window has no room for cannot hold the keyboard.
    let editing = s.focus == DiffFocus::Editor && !areas.editor.is_empty();
    let hint = if editing {
        "Editing the message · Enter newline · Ctrl+Enter commit · Ctrl+G diff · Esc close"
    } else if ctx.git_index_v1 {
        "↑↓ files · PgUp/PgDn hunks · Shift+↑↓ lines · s stage · d discard · 1/2/3 view · Esc"
    } else {
        "↑↓ files · PgUp/PgDn hunks · Tab view · Ctrl+G message · Esc close"
    };
    frame(p, g, "Git diff", Some(&s.worktree), hint);
    action_bar(p, &areas, s, ctx);
    views_bar(p, &areas, s, ctx);
    caption(p, &areas, s, ctx);
    files(p, &areas, s);
    editor(p, &areas, s, ctx.staged.as_deref());
    let roles = p.roles();
    p.vline(areas.split, areas.list.y, areas.list.h, roles.border_soft);
    head(p, &areas, s);
    lines(p, &areas, s, scale, ctx.git_index_v1);
    if editing {
        p.focus_ring(areas.editor, radius::MD);
    } else {
        p.focus_ring(areas.list, radius::MD);
    }
}

/// One button of the bar at `rect`: its hit, its name and its state all come
/// from the item, which comes from [`diff_bar`].
fn button(p: &mut Painter<'_>, item: &Item, rect: Rect, kind: ButtonKind) {
    let control = Control::new(
        p.id(&("diff-action", item.code)),
        rect,
        Hit::Surface(SurfaceHit::Action(item.code)),
    )
    .selected(item.selected)
    .enabled(item.enabled);
    p.button(control, &item.label, kind);
}

/// The first row: what acts on the selection and the repository, at their
/// natural width left to right; what does not fit is left out (it stays on its
/// key), and the commit button keeps the right edge.
fn action_bar(p: &mut Painter<'_>, a: &geom::DiffAreas, s: &DiffState, ctx: &DiffCtx<'_>) {
    let label_ty = p.style(Type::Label);
    let pad = p.sp(space::MD);
    let gap = p.sp(space::XS);
    let bar = a.actions;
    if bar.is_empty() {
        return;
    }
    let env = ctx.env();
    let commit = diff_bar::commit(s, &env);
    let commit_w = p.measure(&commit.label, &label_ty) + 2.0 * pad;
    let commit_x = bar.x + bar.w - commit_w;
    let show_commit = commit_w <= bar.w;
    let limit = if show_commit {
        commit_x - gap
    } else {
        bar.x + bar.w
    };
    let mut x = bar.x;
    for item in diff_bar::bar(s, &env) {
        let w = p.measure(&item.label, &label_ty) + 2.0 * pad;
        if x + w > limit {
            break;
        }
        button(p, &item, Rect::new(x, bar.y, w, bar.h), ButtonKind::Outline);
        x += w + gap;
    }
    if show_commit {
        debug_assert_eq!(commit.weight, Weight::Primary);
        button(
            p,
            &commit,
            Rect::new(commit_x, bar.y, commit_w, bar.h),
            ButtonKind::Filled,
        );
    }
}

/// The second row: "Show" the Branch, Unstaged or Staged comparison, then the
/// layout and paging. The current view is the filled one.
fn views_bar(p: &mut Painter<'_>, a: &geom::DiffAreas, s: &DiffState, ctx: &DiffCtx<'_>) {
    let bar = a.views;
    if bar.is_empty() {
        return;
    }
    let roles = p.roles();
    let label_ty = p.style(Type::Label);
    let pad = p.sp(space::MD);
    let gap = p.sp(space::XS);
    let items = diff_bar::views(s, &ctx.env());
    let mut x = bar.x;
    if ctx.git_index_v1 {
        let w = p.text_fit(
            "Show",
            &p.style(Type::Caption),
            x,
            bar.y,
            bar.h,
            bar.w,
            roles.text_3,
        );
        x += w + gap * 2.0;
    }
    for item in &items {
        let w = p.measure(&item.label, &label_ty) + 2.0 * pad;
        if x + w > bar.x + bar.w {
            break;
        }
        let is_view = matches!(
            item.code,
            diff_bar::code::VIEW_BRANCH
                | diff_bar::code::VIEW_UNSTAGED
                | diff_bar::code::VIEW_STAGED
        );
        let kind = if is_view && item.selected {
            ButtonKind::Filled
        } else if is_view {
            ButtonKind::Outline
        } else {
            ButtonKind::Ghost
        };
        button(p, item, Rect::new(x, bar.y, w, bar.h), kind);
        x += w + gap;
        // A gap after the last view button separates the views from the layout.
        if item.code == diff_bar::code::VIEW_STAGED {
            x += gap * 2.0;
        }
    }
}

fn caption(p: &mut Painter<'_>, a: &geom::DiffAreas, s: &DiffState, ctx: &DiffCtx<'_>) {
    if a.caption.is_empty() {
        return;
    }
    let roles = p.roles();
    let ty = p.style(Type::Caption);
    let busy = s
        .busy
        .as_deref()
        .or(ctx.git_busy)
        .is_some_and(|op| !op.is_empty());
    let (text, color) = if let Some(st) = ctx.stale {
        (
            format!(
                "{} · stage, commit, pull and push are off: {}",
                stale::caption(st.since_ms, ctx.now_ms),
                stale::MUTATION_REASON
            ),
            roles.warn.fg,
        )
    } else {
        match (&s.error, busy) {
            (Some(e), _) => (e.clone(), roles.error.fg),
            (None, true) => ("Operation in progress…".to_owned(), roles.info.fg),
            (None, false) => (
                diff_bar::caption_for(s.against, ctx.git_index_v1).to_owned(),
                roles.text_3,
            ),
        }
    };
    p.text_fit(
        &text,
        &ty,
        a.caption.x,
        a.caption.y,
        a.caption.h,
        a.caption.w,
        color,
    );
}

fn files(p: &mut Painter<'_>, a: &geom::DiffAreas, s: &DiffState) {
    let roles = p.roles();
    let body = p.style(Type::Body);
    let row_h = p.sp(geom::LIST_ROW_H);
    let list = a.list;
    let capacity = geom::capacity(list, row_h);
    if s.files.is_empty() {
        p.text_fit(
            "No changed files",
            &body,
            list.x + p.sp(space::SM),
            list.y,
            row_h,
            list.w,
            roles.text_3,
        );
    }
    let start = s.top.min(s.files.len().saturating_sub(capacity));
    for index in s.list.visible(start as f32, capacity as f32) {
        let Some(file) = s.files.get(index) else {
            continue;
        };
        let rect = Rect::new(
            list.x,
            list.y + index.saturating_sub(start) as f32 * row_h,
            list.w,
            row_h,
        );
        let selected = index == s.selected;
        let file_id = p.id(&("diff-file", index));
        p.name(
            file_id,
            &format!(
                "{} {}, {} added, {} removed",
                diff::status_word(file),
                file.path,
                file.additions,
                file.deletions
            ),
        );
        p.list_row(
            Control::new(
                file_id,
                rect,
                Hit::Surface(SurfaceHit::Row(u16::try_from(index).unwrap_or(u16::MAX))),
            )
            .selected(selected),
            rect,
            selected,
            false,
        );
        let pad = p.sp(space::SM);
        let status = diff::status_label(file);
        let tone = match status {
            "A" => roles.success,
            "D" => roles.error,
            _ => roles.warn,
        };
        let status_w = p.sp(space::LG);
        let bold = p.bold(Type::Label);
        p.text(status, &bold, rect.x + pad, rect.y, rect.h, tone.fg);
        // Counts at the right edge, the path in what is left between.
        let counts = format!("+{} −{}", file.additions, file.deletions);
        let caption = p.style(Type::Caption);
        let cw = if rect.w < p.sp(size::DIFF_NARROW_LIST_W) {
            0.0
        } else {
            p.text_right(
                &counts,
                &caption,
                rect.x + rect.w - pad,
                rect.y,
                rect.h,
                roles.text_3,
            )
        };
        let path_x = rect.x + pad + status_w;
        p.text_fit(
            &file.path,
            &body,
            path_x,
            rect.y,
            rect.h,
            (rect.x + rect.w - pad - cw - p.sp(space::SM) - path_x).max(0.0),
            roles.text,
        );
    }
}

fn editor(p: &mut Painter<'_>, a: &geom::DiffAreas, s: &DiffState, staged: Option<&[String]>) {
    if a.editor.is_empty() {
        return;
    }
    let roles = p.roles();
    p.rquad(a.editor, roles.raised, roles.border, p.hair(), radius::MD);
    // The box takes a click (it puts the keyboard here) and is a text field.
    let editor_id = p.id("diff-editor");
    p.area(editor_id, a.editor, Hit::Surface(SurfaceHit::Search));
    let inner = inset(
        a.editor,
        p.sp(space::SM),
        p.sp(space::XS),
        p.sp(space::SM),
        p.sp(space::XS),
    );
    p.text_input_multiline(
        inner,
        &s.message,
        "Commit message (subject ≤ 72 chars) · Ctrl+G to type here",
        s.focus == DiffFocus::Editor,
    );
    if a.counter.is_empty() {
        return;
    }
    let subject = s.message.text().lines().next().unwrap_or("");
    let len = subject.chars().count();
    let ty = p.style(Type::Caption);
    let left = format!("Subject {len}/{SUBJECT_LIMIT}");
    let pad = p.sp(space::SM);
    let used = p.text(
        &left,
        &ty,
        a.counter.x + pad,
        a.counter.y,
        a.counter.h,
        if len > SUBJECT_LIMIT {
            roles.warn.fg
        } else {
            roles.text_3
        },
    );
    // What a commit would take: the staged set the panel reported.
    let x = a.counter.x + pad + used + p.sp(space::MD);
    let tone = if staged.is_some_and(<[String]>::is_empty) {
        roles.warn.fg
    } else {
        roles.text_2
    };
    p.text_fit(
        &diff::staged_summary(staged),
        &ty,
        x,
        a.counter.y,
        a.counter.h,
        (a.counter.x + a.counter.w - x).max(0.0),
        tone,
    );
}

fn head(p: &mut Painter<'_>, a: &geom::DiffAreas, s: &DiffState) {
    if a.head.is_empty() {
        return;
    }
    let roles = p.roles();
    let r = a.head;
    // Tab flips the view only while the diff has the keyboard; the editor
    // would not hear it, so it is not offered then.
    let tab = s.focus == DiffFocus::Diff || a.editor.is_empty();
    let mode = match (s.mode, tab) {
        (DiffMode::Unified, true) => "unified · Tab for side by side",
        (DiffMode::SideBySide, true) => "side by side · Tab for unified",
        (DiffMode::Unified, false) => "unified",
        (DiffMode::SideBySide, false) => "side by side",
    };
    let label = p.style(Type::Caption);
    let mw = p.text_right(mode, &label, r.x + r.w, r.y, r.h, roles.text_3);
    let name = s
        .selected_file()
        .map_or("No changed files", |f| f.path.as_str());
    let bold = p.bold(Type::Body);
    let name_w = p.text_fit(
        name,
        &bold,
        r.x,
        r.y,
        r.h,
        (r.w - mw - p.sp(space::MD)).max(0.0),
        roles.text,
    );
    if let FileLoad::Ready(body) = &s.file
        && body.total_hunks > 0
    {
        let mut x = r.x + name_w + p.sp(space::SM);
        let right = r.x + r.w - mw - p.sp(space::MD);
        let hunks = format!("hunk {}/{}", s.hunk_selected + 1, body.total_hunks);
        x += p.text_fit(
            &hunks,
            &label,
            x,
            r.y,
            r.h,
            (right - x).max(0.0),
            roles.text_3,
        ) + p.sp(space::MD);
        if let Some((from, to)) = s.selection() {
            let text = if from == to {
                format!("line {from} selected")
            } else {
                format!("lines {from}–{to} selected")
            };
            p.text_fit(
                &text,
                &label,
                x,
                r.y,
                r.h,
                (right - x).max(0.0),
                roles.accent_text,
            );
        }
    }
}

fn lines(p: &mut Painter<'_>, a: &geom::DiffAreas, s: &DiffState, scale: f32, git_index_v1: bool) {
    let roles = p.roles();
    let area = a.lines;
    if area.is_empty() {
        return;
    }
    let body = p.style(Type::Body);
    let row_h = geom::diff_line_h(scale);
    let file = match &s.file {
        FileLoad::Idle | FileLoad::Loading => {
            let text = if s.files.is_empty() {
                "Loading changes…"
            } else {
                "Loading diff…"
            };
            p.text_fit(text, &body, area.x, area.y, row_h, area.w, roles.text_3);
            return;
        }
        FileLoad::Error(e) => {
            let text = format!("Unable to load diff: {}", s.error.as_deref().unwrap_or(e));
            p.text_fit(&text, &body, area.x, area.y, row_h, area.w, roles.error.fg);
            return;
        }
        FileLoad::TooLarge => {
            let text = "Diff exceeds the daemon's 512 KiB file budget";
            p.text_fit(text, &body, area.x, area.y, row_h, area.w, roles.warn.fg);
            return;
        }
        FileLoad::Ready(file) => file,
    };
    let Some(hunk) = file.hunks.get(s.hunk_selected) else {
        p.text_fit(
            "No hunks in this file",
            &body,
            area.x,
            area.y,
            row_h,
            area.w,
            roles.text_3,
        );
        return;
    };
    let mono = p.style(Type::Mono);
    // The hunk header is a band of its own.
    p.fill(Rect::new(area.x, area.y, area.w, row_h), roles.info.bg);
    p.text_fit(
        &hunk.header,
        &mono,
        area.x + p.sp(space::SM),
        area.y,
        row_h,
        (area.w - p.sp(space::SM)).max(0.0),
        roles.info.fg,
    );
    if hunk.truncated {
        let note = p.style(Type::Caption);
        p.text_right(
            "lines omitted to fit the reply",
            &note,
            area.x + area.w - p.sp(space::SM),
            area.y,
            row_h,
            roles.warn.fg,
        );
    }
    let rows_area = Rect::new(area.x, area.y + row_h, area.w, (area.h - row_h).max(0.0));
    let capacity = geom::capacity(rows_area, row_h);
    let all = diff::rows(hunk, s.mode);
    for (n, row) in all.iter().skip(s.line_top).take(capacity).enumerate() {
        let r = Rect::new(
            rows_area.x,
            rows_area.y + n as f32 * row_h,
            rows_area.w,
            row_h,
        );
        match s.mode {
            DiffMode::Unified => unified_row(p, r, row, &mono),
            DiffMode::SideBySide => split_row(p, r, row, &mono),
        }
        if git_index_v1 && s.mode == DiffMode::Unified {
            let line_index = s.line_top + n;
            let row_no = line_index + 1;
            if s.selection()
                .is_some_and(|(from, to)| (from..=to).contains(&row_no))
            {
                // The selected range: a wash over the row and a bar at its
                // left edge, so it reads on added and removed rows alike.
                p.fill(
                    r,
                    crate::theme::alpha(roles.accent, crate::ui::tokens::opacity::TINT),
                );
                p.fill(
                    Rect::new(r.x, r.y, p.px(size::ACCENT_BAR), r.h),
                    roles.accent,
                );
            }
            let id = p.id(&("diff-line", line_index));
            let name = hunk.lines.get(line_index).map_or_else(
                || format!("Line {row_no}"),
                |line| {
                    let kind = match line.kind {
                        thegn_proto::control_dto::GitDiffLineKind::Add => "added",
                        thegn_proto::control_dto::GitDiffLineKind::Del => "removed",
                        thegn_proto::control_dto::GitDiffLineKind::Context
                        | thegn_proto::control_dto::GitDiffLineKind::Unknown => "context",
                    };
                    format!("Line {row_no}, {kind}: {}", line.text)
                },
            );
            p.name(id, &name);
            p.area(
                id,
                r,
                Hit::Surface(SurfaceHit::Link(
                    u16::try_from(line_index).unwrap_or(u16::MAX),
                )),
            );
        }
    }
}

/// The tone of one side of a row (`None` for context).
fn tone_of(class: RowClass, new_side: bool, roles: &Roles) -> Option<Tone> {
    match (class, new_side) {
        (RowClass::Context, _) => None,
        (RowClass::Del, _) | (RowClass::Change, false) => Some(roles.error),
        (RowClass::Add, _) | (RowClass::Change, true) => Some(roles.success),
    }
}

/// A line number right-aligned in a gutter ending at `x + w`.
fn gutter(p: &mut Painter<'_>, no: Option<u64>, x: f32, w: f32, r: Rect, mono: &TextStyle) {
    if let Some(no) = no {
        let color = p.roles().text_off;
        p.text_right(&no.to_string(), mono, x + w, r.y, r.h, color);
    }
}

fn unified_row(p: &mut Painter<'_>, r: Rect, row: &DiffRow, mono: &TextStyle) {
    let roles = p.roles();
    if let Some(t) = tone_of(row.class, row.class == RowClass::Add, roles) {
        p.fill(r, t.bg);
    }
    let num_w = p.measure("88888", mono);
    let pad = p.sp(space::SM);
    let old_x = r.x + pad;
    let new_x = old_x + num_w + pad;
    // A narrow pane keeps only one column of numbers (the new side's, or the
    // old side's for a deletion).
    let wide = r.w >= p.sp(size::DIFF_NARROW_LINES_W);
    let new_x = if wide { new_x } else { old_x };
    if wide {
        gutter(
            p,
            row.old.as_ref().and_then(|l| l.no),
            old_x,
            num_w,
            r,
            mono,
        );
    }
    let number = if wide {
        row.new.as_ref().and_then(|l| l.no)
    } else {
        row.new.as_ref().or(row.old.as_ref()).and_then(|l| l.no)
    };
    gutter(p, number, new_x, num_w, r, mono);
    let marker_x = new_x + num_w + pad;
    let (marker, color) = match row.class {
        RowClass::Del => ("-", roles.error.fg),
        RowClass::Add => ("+", roles.success.fg),
        _ => (" ", roles.text_2),
    };
    p.text(marker, mono, marker_x, r.y, r.h, color);
    let text_x = marker_x + p.measure("+ ", mono);
    if let Some(l) = row.new.as_ref().or(row.old.as_ref()) {
        let color = if row.class == RowClass::Context {
            roles.text_2
        } else {
            roles.text
        };
        p.text_fit(
            &l.text,
            mono,
            text_x,
            r.y,
            r.h,
            (r.x + r.w - text_x).max(0.0),
            color,
        );
    }
}

fn split_row(p: &mut Painter<'_>, r: Rect, row: &DiffRow, mono: &TextStyle) {
    let roles = p.roles();
    let half = (r.w / 2.0).floor();
    let num_w = p.measure("8888", mono);
    let pad = p.sp(space::SM);
    let sides = [
        (Rect::new(r.x, r.y, half, r.h), row.old.as_ref(), false),
        (
            Rect::new(r.x + half, r.y, r.w - half, r.h),
            row.new.as_ref(),
            true,
        ),
    ];
    let words = match (&row.old, &row.new, row.class) {
        (Some(a), Some(b), RowClass::Change) => Some(diff::changed_word_span(&a.text, &b.text)),
        _ => None,
    };
    for (rect, line, is_new) in sides {
        let Some(l) = line else { continue };
        let tone = tone_of(row.class, is_new, roles);
        if let Some(t) = tone {
            p.fill(rect, t.bg);
        }
        let text_x = rect.x + pad + num_w + pad;
        if let (Some((old, new)), Some(t)) = (&words, tone) {
            let span = if is_new { new } else { old };
            let x = text_x + p.measure(&l.text[..span.start], mono);
            let w = p.measure(&l.text[span.clone()], mono);
            // Only what the (possibly ellipsized) text can show.
            let right = rect.x + rect.w - pad;
            let (x0, x1) = (x.min(right), (x + w).min(right));
            if x1 > x0 {
                p.fill(Rect::new(x0, rect.y, x1 - x0, rect.h), t.line);
            }
        }
        gutter(p, l.no, rect.x + pad, num_w, rect, mono);
        let color = if row.class == RowClass::Context {
            roles.text_2
        } else {
            roles.text
        };
        p.text_fit(
            &l.text,
            mono,
            text_x,
            rect.y,
            rect.h,
            (rect.x + rect.w - text_x - pad).max(0.0),
            color,
        );
    }
    p.vline(r.x + half, r.y, r.h, roles.border_soft);
}
