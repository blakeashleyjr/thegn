//! Daemon-backed global search and guarded replacement.
//!
//! One column under the query field: the replacement and glob fields, the
//! option buttons, a status line, then the list (matches, a replacement
//! preview, or the files an apply wrote). What fits is decided by
//! `search::plan`, so a short window loses its option buttons and captions
//! before it loses the list, and the Tab order only visits fields that are
//! drawn.

use thegn_gfx::Rect;

use super::surface::frame;
use crate::hit::Hit;
use crate::surfaces::geom::{self, Geom};
use crate::surfaces::search::{self, Mode, SearchState};
use crate::surfaces::{SurfaceHit, search_rules as rules};
use crate::ui::painter::Painter;
use crate::ui::tokens::{Type, radius, size, space};
use crate::ui::widgets::{ButtonKind, Control};

/// What a labelled text field needs besides its rectangle and its text.
pub(super) struct FieldSpec<'a> {
    /// The name the accessibility tree gives it.
    pub name: &'a str,
    /// Shown while it is empty.
    pub placeholder: &'a str,
    /// It has the keyboard.
    pub focused: bool,
    /// Its text is refused.
    pub invalid: bool,
}

pub(super) fn input_field(
    p: &mut Painter<'_>,
    rect: Rect,
    input: &crate::ui::text_input::TextInput,
    spec: FieldSpec<'_>,
    hit: Hit,
) {
    let FieldSpec {
        name,
        placeholder,
        focused,
        invalid,
    } = spec;
    if rect.is_empty() {
        return;
    }
    let roles = p.roles();
    let edge = if invalid {
        roles.error.fg
    } else if focused {
        roles.accent
    } else {
        roles.border
    };
    p.rquad(rect, roles.base, edge, p.hair(), radius::MD);
    let id = p.id(&("global-search-field", name));
    p.name(id, &format!("{name}, {}", input.text()));
    p.area(id, rect, hit);
    let pad = p.sp(space::MD);
    p.text_input(
        Rect::new(rect.x + pad, rect.y, (rect.w - pad - pad).max(0.0), rect.h),
        input,
        placeholder,
        focused,
    );
}

pub(super) fn paint(p: &mut Painter<'_>, g: &Geom, s: &SearchState, available: bool) {
    let roles = p.roles();
    let hint = match s.mode {
        Mode::Confirm => {
            "\u{2190}/\u{2192} choose \u{b7} Enter confirm \u{b7} Esc back (Cancel is the default)"
        }
        Mode::Replace => {
            "Tab fields \u{b7} Enter preview \u{b7} Alt+R/C/W options \u{b7} Esc close"
        }
        Mode::Search => {
            "Enter search \u{b7} \u{2191}/\u{2193} select \u{b7} Alt+A scope \u{b7} Alt+R/C/W options \u{b7} Esc close"
        }
        Mode::Applied => "Enter start another \u{b7} Esc close",
    };
    frame(
        p,
        g,
        if s.mode == Mode::Search {
            "Search"
        } else {
            "Search and replace"
        },
        None,
        hint,
    );
    let problem = s.problem();
    let bad = |field: usize| problem.as_ref().is_some_and(|p| p.field == field);
    let scale = p.tokens().scale.max(f32::EPSILON);
    let plan = search::plan(g.body.h / scale, s.mode);

    field_row(
        p,
        g.search,
        &s.query,
        FieldSpec {
            name: "Search query",
            placeholder: "Search file contents\u{2026}",
            focused: s.focused_field == rules::QUERY,
            invalid: bad(rules::QUERY),
        },
        Hit::Surface(SurfaceHit::Search),
    );

    let body = g.body;
    let bottom = body.y + body.h;
    let (caption, label) = (p.style(Type::Caption), p.style(Type::Label));
    let caption_h = p.line(Type::Caption);
    let input_h = p.px(size::CONTROL_H);
    let gap = p.sp(space::SM);
    let mut top = body.y;

    // A labelled field row: the caption (when the plan has room) over the field.
    let place = |p: &mut Painter<'_>,
                 top: &mut f32,
                 x: f32,
                 w: f32,
                 title: &str,
                 field: usize,
                 input: &crate::ui::text_input::TextInput,
                 placeholder: &str,
                 hit: SurfaceHit| {
        let label_h = if plan.labels { caption_h } else { 0.0 };
        if *top + label_h + input_h > bottom {
            return;
        }
        if plan.labels {
            p.text_fit(title, &caption, x, *top, caption_h, w, p.roles().text_2);
        }
        input_field(
            p,
            Rect::new(x, *top + label_h, w, input_h),
            input,
            FieldSpec {
                name: title,
                placeholder,
                focused: s.focused_field == field,
                invalid: bad(field),
            },
            Hit::Surface(hit),
        );
    };
    if plan.replacement {
        place(
            p,
            &mut top,
            body.x,
            body.w,
            "Replacement",
            rules::REPLACEMENT,
            &s.replacement,
            "Replacement text\u{2026}",
            SurfaceHit::Action(6),
        );
        top += (if plan.labels { caption_h } else { 0.0 }) + input_h + gap;
    }
    if plan.globs {
        let col_w = ((body.w - gap) / 2.0).max(0.0);
        place(
            p,
            &mut top,
            body.x,
            col_w,
            "Include globs",
            rules::INCLUDE,
            &s.include,
            "Include (src/**/*.rs)",
            SurfaceHit::Action(7),
        );
        place(
            p,
            &mut top,
            body.x + col_w + gap,
            col_w,
            "Exclude globs",
            rules::EXCLUDE,
            &s.exclude,
            "Exclude (target/**)",
            SurfaceHit::Action(8),
        );
        top += (if plan.labels { caption_h } else { 0.0 }) + input_h + gap;
    }

    // The option buttons.
    if plan.options && top + input_h <= bottom {
        let mut x = body.x;
        let mut options = vec![
            (search::option::REGEX, "Regex", s.regex),
            (search::option::CASE, "Case", s.case_sensitive),
            (search::option::WORD, "Whole word", s.whole_word),
        ];
        if s.mode == Mode::Search {
            options.push((
                search::option::SCOPE,
                if s.scope == search::Scope::All {
                    "All worktrees"
                } else {
                    "This worktree"
                },
                s.scope == search::Scope::All,
            ));
        }
        for (hit, title, on) in options {
            let w = p.measure(title, &label) + 2.0 * p.sp(space::MD);
            if x + w > body.x + body.w {
                break;
            }
            let rect = Rect::new(x, top, w, input_h);
            let id = p.id(&("search-option", hit));
            p.name(id, &format!("{title}, {}", if on { "on" } else { "off" }));
            p.button(
                Control::new(id, rect, Hit::Surface(SurfaceHit::Action(hit))).selected(on),
                title,
                ButtonKind::Outline,
            );
            x += w + gap;
        }
        top += input_h + gap;
    }

    // The status line.
    let (status, tone) = status_line(
        s,
        available,
        problem.as_ref().map(|p| p.text.as_str()),
        roles,
    );
    // A refusal or a note may need two lines to be read whole.
    let lines = p.wrap(&status, &caption, body.w, 2);
    let mut lines = if lines.is_empty() {
        vec![String::new()]
    } else {
        lines
    };
    if top + caption_h * lines.len() as f32 > bottom {
        lines.truncate(1);
    }
    let status_h = caption_h * lines.len() as f32;
    if top + status_h <= bottom {
        let id = p.id("search-status");
        p.area(
            id,
            Rect::new(body.x, top, body.w, status_h),
            Hit::Surface(SurfaceHit::Panel),
        );
        p.name(id, &status);
        for (n, line) in lines.iter().enumerate() {
            p.text_fit(
                line,
                &caption,
                body.x,
                top + n as f32 * caption_h,
                caption_h,
                body.w,
                tone,
            );
        }
    }
    top += status_h + p.sp(space::XS);

    // The confirmation.
    if s.mode == Mode::Confirm {
        let count = s.preview.as_ref().map_or(0, |pv| pv.replacements.len());
        let files = s
            .preview
            .as_ref()
            .map_or(0, |pv| search::groups(&pv.replacements).len());
        let line = p.line(Type::Body);
        if top + line + gap + input_h <= bottom {
            let text = format!("Apply {count} replacements across {files} files?");
            p.text_fit(
                &text,
                &p.bold(Type::Body),
                body.x,
                top,
                line,
                body.w,
                roles.warn.fg,
            );
            top += line + gap;
            let pad = p.sp(space::MD);
            let cancel_w = p.measure("Cancel", &label) + 2.0 * pad;
            let apply_w = p.measure("Apply", &label) + 2.0 * pad;
            let cancel = Rect::new(body.x, top, cancel_w, input_h);
            let apply = Rect::new(cancel.x + cancel_w + gap, top, apply_w, input_h);
            let (cancel_id, apply_id) = (p.id("replace-cancel"), p.id("replace-apply"));
            p.name(cancel_id, "Cancel the replacement (the default)");
            p.name(apply_id, &format!("Apply {count} replacements"));
            p.button(
                Control::new(cancel_id, cancel, Hit::Surface(SurfaceHit::Action(4)))
                    .selected(!s.confirm_apply),
                "Cancel",
                ButtonKind::Outline,
            );
            p.button(
                Control::new(apply_id, apply, Hit::Surface(SurfaceHit::Action(5)))
                    .selected(s.confirm_apply)
                    .enabled(!s.in_flight && !s.stale && available && count > 0),
                "Apply",
                ButtonKind::Filled,
            );
            top += input_h + gap;
        }
    }

    let list = Rect::new(body.x, top, body.w, (bottom - top).max(0.0));
    match s.mode {
        Mode::Applied => applied_list(p, list, s),
        Mode::Search => result_list(
            p,
            list,
            s,
            &s.results.iter().collect::<Vec<_>>(),
            "No matches",
        ),
        Mode::Replace | Mode::Confirm => {
            let rows = s
                .preview
                .as_ref()
                .map(|pv| pv.replacements.iter().collect::<Vec<_>>())
                .unwrap_or_default();
            result_list(
                p,
                list,
                s,
                &rows,
                if s.in_flight {
                    "Building the preview\u{2026}"
                } else {
                    "No replacement preview yet"
                },
            );
        }
    }
}

/// The query field's band: inset like the other surfaces' filter fields.
fn field_row(
    p: &mut Painter<'_>,
    band: Rect,
    input: &crate::ui::text_input::TextInput,
    spec: FieldSpec<'_>,
    hit: Hit,
) {
    if band.is_empty() {
        return;
    }
    let rect = crate::layout::inset(band, 0.0, p.sp(space::XS), 0.0, p.sp(space::XS));
    input_field(p, rect, input, spec, hit);
}

/// The status line's words and colour.
fn status_line(
    s: &SearchState,
    available: bool,
    problem: Option<&str>,
    roles: &crate::ui::tokens::Roles,
) -> (String, thegn_gfx::Rgba) {
    if !available {
        return (
            "Search is not available on this daemon".into(),
            roles.warn.fg,
        );
    }
    if let Some(problem) = problem {
        return (problem.to_string(), roles.error.fg);
    }
    if s.stale {
        return (
            "Worktree data is stale; search is waiting for a live update".into(),
            roles.warn.fg,
        );
    }
    if let Some(message) = &s.message {
        let good = s.mode == Mode::Applied && s.outcome.as_ref().is_some_and(|o| o.failed() == 0);
        return (
            message.clone(),
            if good {
                roles.success.fg
            } else {
                roles.warn.fg
            },
        );
    }
    if s.in_flight {
        return (
            if s.mode == Mode::Search {
                "Searching\u{2026}"
            } else {
                "Working\u{2026}"
            }
            .into(),
            roles.text_2,
        );
    }
    let summary = match s.mode {
        Mode::Search => search::summary(&s.results, "match", "matches", s.truncated),
        Mode::Replace => s
            .preview
            .as_ref()
            .and_then(|pv| search::summary(&pv.replacements, "replacement", "replacements", false)),
        // The confirmation line under it says the same.
        Mode::Confirm => None,
        Mode::Applied => None,
    };
    (summary.unwrap_or_default(), roles.text_2)
}

/// The rows of a search or a replacement preview, grouped by file.
fn result_list(
    p: &mut Painter<'_>,
    list: Rect,
    s: &SearchState,
    rows: &[&thegn_proto::control_dto::SearchResultRow],
    empty: &str,
) {
    let roles = p.roles();
    let row_h = p.px(geom::TWO_LINE_ROW_H);
    let visible = geom::capacity(list, row_h);
    if rows.is_empty() {
        if visible > 0 {
            p.empty_state(list, empty, &[], roles.text_2);
        }
        return;
    }
    let start = s.selected.saturating_sub(visible.saturating_sub(1));
    let (body, caption) = (p.style(Type::Body), p.style(Type::Caption));
    let pad = p.sp(space::MD);
    let mut previous: Option<(&str, &str)> = None;
    for (k, rect) in geom::rows(list, row_h, start, rows.len())
        .iter()
        .enumerate()
    {
        let i = start + k;
        let row = rows[i];
        let id = p.id(&("global-search-result", i));
        p.name(
            id,
            &format!("{} line {}, {}", row.path, row.line, row.preview),
        );
        p.list_row(
            Control::new(
                id,
                *rect,
                Hit::Surface(SurfaceHit::Row(u16::try_from(i).unwrap_or(u16::MAX))),
            )
            .selected(i == s.selected),
            *rect,
            true,
            false,
        );
        let file = (row.worktree.as_str(), row.path.as_str());
        let location = if previous == Some(file) {
            format!("  line {}", row.line)
        } else if s.scope == search::Scope::All && s.mode == Mode::Search {
            format!("{} \u{b7} {}:{}", row.worktree, row.path, row.line)
        } else {
            format!("{}:{}", row.path, row.line)
        };
        previous = Some(file);
        let half = rect.h / 2.0;
        let inner = (rect.w - 2.0 * pad).max(0.0);
        p.text_fit(
            &location,
            &body,
            rect.x + pad,
            rect.y,
            half,
            inner,
            roles.text,
        );
        if s.mode == Mode::Search {
            match search::highlight(&row.preview, s.query.text(), s.regex, row.column) {
                Some((from, to)) => {
                    // The text before, the match, the text after: each fitted into
                    // what is left of the row.
                    let right = rect.x + rect.w - pad;
                    let mut x = rect.x + pad;
                    for (part, color) in [
                        (&row.preview[..from], roles.text_2),
                        (&row.preview[from..to], roles.accent_text),
                        (&row.preview[to..], roles.text_2),
                    ] {
                        x += p.text_fit(
                            part,
                            &caption,
                            x,
                            rect.y + half,
                            half,
                            (right - x).max(0.0),
                            color,
                        );
                    }
                }
                None => {
                    p.text_fit(
                        &row.preview,
                        &caption,
                        rect.x + pad,
                        rect.y + half,
                        half,
                        inner,
                        roles.text_2,
                    );
                }
            }
        } else {
            let after = row.replacement.as_deref().unwrap_or_default();
            let right = rect.x + rect.w - pad;
            let mut x = rect.x + pad;
            for (part, color) in [
                (row.preview.as_str(), roles.text_3),
                ("  \u{2192}  ", roles.text_3),
                (after, roles.accent_text),
            ] {
                x += p.text_fit(
                    part,
                    &caption,
                    x,
                    rect.y + half,
                    half,
                    (right - x).max(0.0),
                    color,
                );
            }
        }
    }
}

/// The files an apply wrote, and the ones it could not.
fn applied_list(p: &mut Painter<'_>, list: Rect, s: &SearchState) {
    let roles = p.roles();
    let files = s
        .outcome
        .as_ref()
        .map(|o| o.files.as_slice())
        .unwrap_or_default();
    let row_h = p.px(geom::TWO_LINE_ROW_H);
    let visible = geom::capacity(list, row_h);
    if files.is_empty() {
        if visible > 0 {
            p.empty_state(list, "The daemon reported no files", &[], roles.text_2);
        }
        return;
    }
    let (body, caption) = (p.style(Type::Body), p.style(Type::Caption));
    let pad = p.sp(space::MD);
    let start = s.selected.saturating_sub(visible.saturating_sub(1));
    for (k, rect) in geom::rows(list, row_h, start, files.len())
        .iter()
        .enumerate()
    {
        let i = start + k;
        let (path, applied, error) = &files[i];
        let id = p.id(&("global-search-applied", i));
        p.name(
            id,
            &match error {
                Some(error) => format!("{path}, not written: {error}"),
                None => format!("{path}, {applied} replaced"),
            },
        );
        p.list_row(
            Control::new(
                id,
                *rect,
                Hit::Surface(SurfaceHit::Row(u16::try_from(i).unwrap_or(u16::MAX))),
            )
            .selected(i == s.selected),
            *rect,
            true,
            false,
        );
        let half = rect.h / 2.0;
        let inner = (rect.w - 2.0 * pad).max(0.0);
        p.text_fit(path, &body, rect.x + pad, rect.y, half, inner, roles.text);
        let (detail, tone) = match error {
            Some(error) => (format!("not written: {error}"), roles.error.fg),
            None => (format!("{applied} replaced"), roles.success.fg),
        };
        p.text_fit(
            &detail,
            &caption,
            rect.x + pad,
            rect.y + half,
            half,
            inner,
            tone,
        );
    }
}
