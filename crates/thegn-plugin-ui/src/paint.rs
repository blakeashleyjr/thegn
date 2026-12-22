use super::{
    Buffer, Editor, Rect, UiEngine, actions, display_safe, effective_field_height, field_height,
    field_label_width, rows, widgets,
};
use tg_kit::Tok;
use tg_kit::ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Widget as RenderWidget, Wrap},
};
use thegn_core::plugin_api::StyleRole;
use thegn_core::plugin_app::{FieldKind, PresentationState, TableColumn, TableRow, Widget};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub(super) fn paint(ui: &UiEngine, buf: &mut Buffer) {
    let widgets = widgets(ui.view.as_ref());
    let focused = widgets.get(ui.focus).copied().map(|w| w.id());
    if ui.view.is_none() {
        Paragraph::new(format!("Waiting for plugin{}", ui.glyphs.ellipsis)).render(ui.area, buf);
        return;
    }
    for &w in &widgets {
        let Some(area) = ui.layout.get(w.id()).copied() else {
            continue;
        };
        if area.width == 0 || area.height == 0 {
            continue;
        }
        let focus = focused == Some(w.id());
        let sk = ui.selection_key(w.id());
        let selection = ui.selection.get(&sk);
        if let Widget::Grid {
            width,
            height,
            cells,
            ..
        } = w
        {
            let max_x = usize::from(area.width.min(*width));
            let max_y = usize::from(area.height.min(*height));
            for c in cells {
                let cell_width = UnicodeWidthStr::width(c.span.text.as_str());
                let x = usize::from(c.x);
                let y = usize::from(c.y);
                if cell_width == 0 || x >= max_x || y >= max_y {
                    continue;
                }
                let width = cell_width.min(max_x - x);
                let text = clip_columns(c.span.text.as_str(), 0, width);
                if !text.is_empty() {
                    buf.set_stringn(
                        area.x.saturating_add(c.x),
                        area.y.saturating_add(c.y),
                        &text,
                        width,
                        role(ui, c.span.role),
                    );
                }
            }
            continue;
        }
        let title = display_safe(match w {
            Widget::Text { title, .. }
            | Widget::Form { title, .. }
            | Widget::List { title, .. }
            | Widget::Table { title, .. }
            | Widget::Tree { title, .. }
            | Widget::Presentation { title, .. } => title.as_str(),
            Widget::Progress { label, .. } => label.as_str(),
            Widget::Confirm { .. } => "Confirm",
            _ => "Actions",
        });
        let border = ui.theme.fg(if focus { Tok::Accent } else { Tok::Border });
        let block = Block::default()
            .borders(Borders::ALL)
            .title(title.to_string())
            .border_style(border);
        let inner = block.inner(area);
        block.render(area, buf);
        let mut lines: Vec<Line> = Vec::new();
        let mut offset = 0;
        match w {
            Widget::Text { id, text, .. } => {
                lines = text
                    .lines()
                    .map(|l| Line::raw(display_safe(l).into_owned()))
                    .collect();
                offset = *ui.scroll.get(id).unwrap_or(&0);
            }
            Widget::Form {
                id,
                instance,
                fields,
                submit,
                ..
            } => {
                if let Some(state) = ui.forms.get(&ui.key(id, instance)) {
                    let mut y = 0u16;
                    for (i, f) in fields.iter().enumerate() {
                        let Some(editor) = state.fields.get(&f.id) else {
                            continue;
                        };
                        let selected = focus && i == state.field;
                        let prefix = if selected { "> " } else { "  " };
                        let marker = if f.required { "*" } else { "" };
                        let base = ui.theme.fg(if f.disabled {
                            Tok::Faint
                        } else if f.read_only {
                            Tok::Dim
                        } else {
                            Tok::Text
                        });
                        let label = format!("{prefix}{}{marker}: ", display_safe(&f.label));
                        if f.multiline {
                            draw_line(buf, inner, y, state.scroll, &Line::styled(label, base));
                            y += 1;
                            for (line_index, line) in editor
                                .text()
                                .lines()
                                .chain(std::iter::once(""))
                                .enumerate()
                                .skip(editor.scroll_line)
                                .take(3)
                            {
                                draw_line(
                                    buf,
                                    inner,
                                    y,
                                    state.scroll,
                                    &Line::styled(
                                        format!(
                                            "  {}",
                                            clip_columns(
                                                line,
                                                editor.scroll_column,
                                                inner.width.saturating_sub(2) as usize
                                            )
                                        ),
                                        base,
                                    ),
                                );
                                if selected && y >= state.scroll && y - state.scroll < inner.height
                                {
                                    draw_editor_selection(
                                        buf,
                                        inner.x + 2,
                                        inner.y + y - state.scroll,
                                        editor,
                                        line_index,
                                        inner.right(),
                                        ui,
                                    );
                                }
                                y += 1;
                            }
                            // Exactly three editing rows even for an empty final line.
                            let row_height = field_height(f)
                                - u16::from(!f.helper.is_empty())
                                - u16::from(!f.error.is_empty());
                            let expected = fields[..i]
                                .iter()
                                .map(|f| effective_field_height(f, state))
                                .sum::<u16>()
                                + row_height;
                            while y < expected {
                                y += 1;
                            }
                        } else {
                            let value = if !f.choices.is_empty() || f.kind == FieldKind::Choice {
                                f.choices
                                    .iter()
                                    .find(|c| c.value == editor.text())
                                    .map(|c| format!("◀ {} ▶", display_safe(&c.label)))
                                    .unwrap_or_else(|| {
                                        format!("[unavailable: {}]", display_safe(editor.text()))
                                    })
                            } else if f.kind == FieldKind::Toggle {
                                format!("[{}]", if editor.text() == "true" { "x" } else { " " })
                            } else {
                                clip_columns(
                                    editor.text(),
                                    editor.scroll_column,
                                    inner.width.saturating_sub(field_label_width(f)) as usize,
                                )
                            };
                            draw_line(
                                buf,
                                inner,
                                y,
                                state.scroll,
                                &Line::styled(format!("{label}{value}"), base),
                            );
                            if selected
                                && y >= state.scroll
                                && y - state.scroll < inner.height
                                && f.choices.is_empty()
                                && f.kind != FieldKind::Toggle
                            {
                                draw_editor_selection(
                                    buf,
                                    inner.x.saturating_add(field_label_width(f)),
                                    inner.y + y.saturating_sub(state.scroll),
                                    editor,
                                    0,
                                    inner.right(),
                                    ui,
                                );
                            }
                            y += 1;
                        }
                        if !f.helper.is_empty() {
                            draw_line(
                                buf,
                                inner,
                                y,
                                state.scroll,
                                &Line::styled(
                                    format!("  {}", display_safe(&f.helper)),
                                    ui.theme.fg(Tok::Dim),
                                ),
                            );
                            y += 1;
                        }
                        let error = state
                            .errors
                            .get(&f.id)
                            .filter(|s| !s.is_empty())
                            .unwrap_or(&f.error);
                        if !error.is_empty() {
                            draw_line(
                                buf,
                                inner,
                                y,
                                state.scroll,
                                &Line::styled(
                                    format!("  {}", display_safe(error)),
                                    ui.theme.fg(Tok::Red),
                                ),
                            );
                            y += 1;
                        }
                    }
                    draw_line(
                        buf,
                        inner,
                        y,
                        state.scroll,
                        &Line::styled(
                            if state.pending {
                                format!("Saving{} (typing is preserved)", ui.glyphs.ellipsis)
                            } else {
                                format!(
                                    "Ctrl+Enter: {} | Tab: next | Esc: cancel",
                                    display_safe(submit)
                                )
                            },
                            ui.theme.fg(Tok::Dim),
                        ),
                    );
                }
                continue;
            }
            Widget::Confirm { message, .. } => {
                lines.push(Line::raw(display_safe(message).into_owned()));
                lines.push(Line::styled(
                    "Enter: confirm | Esc: cancel",
                    ui.theme.fg(Tok::Dim),
                ));
            }
            Widget::Progress {
                label,
                current,
                total,
                ..
            } => {
                let progress = match (current, total) {
                    (Some(c), Some(t)) => format!("{}: {c}/{t}", display_safe(label)),
                    (Some(c), None) => format!("{}: {c}", display_safe(label)),
                    _ => format!("{}{}", display_safe(label), ui.glyphs.ellipsis),
                };
                lines.push(Line::styled(progress, ui.theme.fg(Tok::Accent)));
                for r in rows(w, selection) {
                    lines.push(Line::raw(format!("> {}", display_safe(&r.label))));
                }
            }
            Widget::Presentation { message, state, .. } => {
                let tok = match state {
                    PresentationState::Error => Tok::Red,
                    PresentationState::Offline | PresentationState::Stale => Tok::Amber,
                    PresentationState::Loading => Tok::Accent,
                    _ => Tok::Dim,
                };
                lines.push(Line::styled(
                    format!("{state:?}: {}", display_safe(message)),
                    ui.theme.fg(tok),
                ));
                for r in rows(w, selection) {
                    lines.push(Line::raw(format!("> {}", display_safe(&r.label))));
                }
            }
            _ => {
                let rows = rows(w, selection);
                let current = selection.and_then(|s| s.current.as_ref());
                let selected = rows
                    .iter()
                    .position(|r| Some(&r.id) == current)
                    .unwrap_or(0);
                let header = usize::from(matches!(w, Widget::Table { .. }));
                let available = (inner.height as usize).saturating_sub(header);
                let start = selected.saturating_sub(available.saturating_sub(1));
                let table_rows: &[TableRow] = if let Widget::Table {
                    rows: table_rows, ..
                } = w
                {
                    table_rows.as_slice()
                } else {
                    &[]
                };
                let tree_parents: Option<std::collections::BTreeSet<&str>> =
                    if let Widget::Tree { items, .. } = w {
                        Some(items.iter().filter_map(|i| i.parent.as_deref()).collect())
                    } else {
                        None
                    };
                if let Widget::Table { columns, .. } = w {
                    let labels = columns
                        .iter()
                        .enumerate()
                        .map(|(i, c)| {
                            format!(
                                "{}{}",
                                if selection.is_some_and(|s| s.column == i) {
                                    ui.glyphs.caret_open
                                } else {
                                    " "
                                },
                                display_safe(&c.label)
                            )
                        })
                        .collect::<Vec<_>>();
                    let label = table_text(
                        columns,
                        &labels,
                        inner.width.saturating_sub(2) as usize,
                        selection.map_or(0, |s| s.hscroll as usize),
                    );
                    lines.push(Line::styled(
                        format!("  {label}"),
                        ui.theme.fg(Tok::Accent).add_modifier(Modifier::BOLD),
                    ));
                }
                for (i, r) in rows.iter().enumerate().skip(start).take(available) {
                    let marker = if selection.is_some_and(|s| s.marked.contains(&r.id)) {
                        ui.glyphs.check
                    } else if i == selected {
                        ">"
                    } else {
                        " "
                    };
                    let tree = if let Some(parents) = &tree_parents {
                        if parents.contains(r.id.as_str()) {
                            if selection.is_some_and(|s| s.expanded.contains(&r.id)) {
                                format!("{} ", ui.glyphs.caret_open)
                            } else {
                                format!("{} ", ui.glyphs.caret_closed)
                            }
                        } else {
                            String::from("  ")
                        }
                    } else {
                        String::new()
                    };
                    let text = if let Widget::Table { columns, .. } = w {
                        let cells = table_rows
                            .get(i)
                            .map(|row| row.cells.as_slice())
                            .unwrap_or(&[]);
                        format!(
                            "{marker} {}",
                            table_text(
                                columns,
                                cells,
                                inner.width.saturating_sub(2) as usize,
                                selection.map_or(0, |s| s.hscroll as usize)
                            )
                        )
                    } else {
                        format!(
                            "{marker} {}{tree}{}",
                            "  ".repeat(r.depth.min(12)),
                            display_safe(&r.label)
                        )
                    };
                    lines.push(Line::styled(
                        clip_columns(
                            &text,
                            if matches!(w, Widget::Table { .. }) {
                                0
                            } else {
                                selection.map_or(0, |s| s.hscroll as usize)
                            },
                            inner.width as usize,
                        ),
                        ui.theme.fg(if r.disabled {
                            Tok::Faint
                        } else if i == selected && focus {
                            Tok::Accent
                        } else {
                            Tok::Text
                        }),
                    ));
                }
            }
        }
        Paragraph::new(lines)
            .scroll((offset, 0))
            .wrap(Wrap { trim: false })
            .render(inner, buf);
        if selection.is_some_and(|s| s.context) {
            let s = selection.expect("context");
            let actions = actions(w);
            let height = (actions.len() as u16 + 2).min(area.height);
            let context = Rect::new(area.x, area.bottom() - height, area.width, height);
            let block = Block::default()
                .borders(Borders::ALL)
                .title("Context actions")
                .border_style(ui.theme.fg(Tok::Accent));
            let cinner = block.inner(context);
            clear(context, buf);
            block.render(context, buf);
            let lines: Vec<_> = actions
                .iter()
                .enumerate()
                .map(|(i, a)| {
                    Line::styled(
                        format!(
                            "{}{}{}",
                            if i == s.action { "> " } else { "  " },
                            display_safe(&a.label),
                            if a.disabled {
                                format!(" ({})", display_safe(&a.disabled_reason))
                            } else {
                                String::new()
                            }
                        ),
                        ui.theme.fg(if a.disabled { Tok::Dim } else { Tok::Text }),
                    )
                })
                .collect();
            Paragraph::new(lines).render(cinner, buf);
        }
    }
    if let Some(popup) = &ui.popup
        && let Some(area) = ui.layout.get(&popup.widget).copied()
    {
        let block = Block::default()
            .borders(Borders::ALL)
            .title(format!(
                "Choose {} type to search {} Esc closes",
                ui.glyphs.middot, ui.glyphs.middot
            ))
            .border_style(ui.theme.fg(Tok::Accent));
        let inner = block.inner(area);
        clear(area, buf);
        block.render(area, buf);
        let mut lines = vec![Line::raw(format!(
            "Search: {}",
            clip_columns(
                popup.query.text(),
                popup.query.scroll_column,
                inner.width.saturating_sub(8) as usize
            )
        ))];
        if let Some(Widget::Form { fields, .. }) =
            widgets.iter().copied().find(|w| w.id() == popup.widget)
            && let Some(f) = fields.iter().find(|f| f.id == popup.field)
        {
            let query = popup.query.text().to_lowercase();
            let options: Vec<_> = f
                .choices
                .iter()
                .filter(|c| c.label.to_lowercase().contains(&query))
                .collect();
            let start = popup
                .index
                .saturating_sub(inner.height.saturating_sub(2) as usize);
            for (i, c) in options
                .iter()
                .enumerate()
                .skip(start)
                .take(inner.height.saturating_sub(1) as usize)
            {
                lines.push(Line::styled(
                    format!(
                        "{}{}{}",
                        if i == popup.index { "> " } else { "  " },
                        display_safe(&c.label),
                        if c.disabled { " (unavailable)" } else { "" }
                    ),
                    ui.theme.fg(if c.disabled { Tok::Dim } else { Tok::Text }),
                ));
            }
        }
        Paragraph::new(lines).render(inner, buf);
        if inner.width > 8 && inner.height > 0 {
            draw_editor_selection(
                buf,
                inner.x + 8,
                inner.y,
                &popup.query,
                0,
                inner.right(),
                ui,
            );
        }
    }
    if ui.recovery_open {
        let area = ui.area;
        clear(area, buf);
        let block = Block::default()
            .borders(Borders::ALL)
            .title(
                format!(
                    "Draft recovery {} </{}: records {} {}/{}: scroll {} Ctrl+Delete: discard {} Esc: close",
                    ui.glyphs.middot, ui.glyphs.arrow_right, ui.glyphs.middot,
                    ui.glyphs.arrow_up, ui.glyphs.arrow_down, ui.glyphs.middot,
                    ui.glyphs.middot,
                ),
            )
            .border_style(ui.theme.fg(Tok::Amber));
        let inner = block.inner(area);
        block.render(area, buf);
        let records = ui.recoveries();
        let mut lines = Vec::new();
        let index = ui.recovery_cursor(records.len());
        if let Some((scope, widget, instance)) = records.get(index) {
            lines.push(Line::styled(
                format!(
                    "Record {}/{} {} scope: {} {} form: {} {} instance: {}",
                    index + 1,
                    records.len(),
                    ui.glyphs.middot,
                    display_safe(scope),
                    ui.glyphs.middot,
                    display_safe(widget),
                    ui.glyphs.middot,
                    display_safe(instance),
                ),
                ui.theme.fg(Tok::Amber),
            ));
            if let Some(values) = ui.recovery_values(scope, widget, instance) {
                for (id, value) in values {
                    lines.push(Line::styled(
                        format!("{}:", display_safe(&id)),
                        ui.theme.fg(Tok::Accent),
                    ));
                    lines.extend(
                        value
                            .lines()
                            .chain(std::iter::once(""))
                            .map(|line| Line::raw(display_safe(line).into_owned())),
                    );
                }
            }
        } else {
            lines.push(Line::raw(
                "No removed unsaved forms. Pending requests remain visible in the status line.",
            ));
        }
        Paragraph::new(lines)
            .scroll((ui.recovery_scroll, 0))
            .wrap(Wrap { trim: false })
            .render(inner, buf);
    }
}
fn draw_line(buf: &mut Buffer, area: Rect, y: u16, scroll: u16, line: &Line) {
    if y >= scroll && y - scroll < area.height {
        line.clone()
            .render(Rect::new(area.x, area.y + y - scroll, area.width, 1), buf);
    }
}
fn clear(area: Rect, buf: &mut Buffer) {
    for y in area.y..area.bottom() {
        for x in area.x..area.right() {
            if let Some(c) = buf.cell_mut((x, y)) {
                c.reset();
            }
        }
    }
}
fn role(ui: &UiEngine, r: StyleRole) -> Style {
    ui.theme.fg(match r {
        StyleRole::Accent => Tok::Accent,
        StyleRole::Error => Tok::Red,
        StyleRole::Warning => Tok::Amber,
        StyleRole::Faint => Tok::Dim,
        _ => Tok::Text,
    })
}
fn clip_columns(s: &str, skip: usize, width: usize) -> String {
    let mut col = 0;
    let mut out = String::new();
    for raw in s.graphemes(true) {
        let clean = display_safe(raw);
        let g = clean.as_ref();
        let w = if g == "\t" {
            4 - col % 4
        } else {
            UnicodeWidthStr::width(g)
        };
        if col >= skip && col + w <= skip + width {
            if g == "\t" {
                out.push_str(&" ".repeat(w));
            } else {
                out.push_str(g);
            }
        }
        col += w;
        if col >= skip + width {
            break;
        }
    }
    out
}

/// The byte offset and text of row `line`, only when `selection` reaches into it.
///
/// Rows break at a `\n` that is its own grapheme (a `\r\n` pair is one grapheme and does not
/// break), so the returned slice segments exactly as it does inside the whole text. The scan stops
/// at the target row, or as soon as a row starts at or past the selection end, so painting one row
/// never segments the rest of a large field.
fn selected_line<'a>(
    text: &'a str,
    selection: &std::ops::Range<usize>,
    line: usize,
) -> Option<(usize, &'a str)> {
    let bytes = text.as_bytes();
    let breaks = bytes
        .iter()
        .enumerate()
        .filter(|&(i, b)| *b == b'\n' && (i == 0 || bytes[i - 1] != b'\r'))
        .map(|(i, _)| i)
        .chain(std::iter::once(text.len()));
    let mut start = 0usize;
    for (index, end) in breaks.enumerate() {
        if start >= selection.end {
            return None;
        }
        if index == line {
            return (selection.start < end).then(|| (start, &text[start..end]));
        }
        start = end + 1;
    }
    None
}

fn draw_editor_selection(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    e: &Editor,
    line: usize,
    right: u16,
    ui: &UiEngine,
) {
    let Some(selection) = e.selection() else {
        return;
    };
    let Some((line_start, text)) = selected_line(e.text(), &selection, line) else {
        return;
    };
    let mut col = 0usize;
    for (offset, raw) in text.grapheme_indices(true) {
        let byte = line_start + offset;
        if byte >= selection.end {
            break;
        }
        let clean = display_safe(raw);
        let g = clean.as_ref();
        let width = if g == "\t" {
            4 - col % 4
        } else {
            UnicodeWidthStr::width(g)
        };
        if byte >= selection.start && col >= e.scroll_column {
            let cx = x.saturating_add((col - e.scroll_column).min(u16::MAX as usize) as u16);
            if cx.saturating_add(width as u16) <= right && buf.area.contains((cx, y).into()) {
                Span::styled(
                    if g == "\t" {
                        " ".repeat(width)
                    } else {
                        g.to_string()
                    },
                    ui.theme.fg(Tok::Bg0).bg(ui.theme.color(Tok::Accent)),
                )
                .render(Rect::new(cx, y, width as u16, 1), buf);
            }
        }
        col += width;
    }
}

/// Format only the visible column window; huge declared widths never allocate huge pads.
fn table_text(columns: &[TableColumn], cells: &[String], width: usize, skip: usize) -> String {
    let fixed: usize = columns.iter().map(|c| c.width.unwrap_or(0) as usize).sum();
    let auto = columns.iter().filter(|c| c.width.is_none()).count();
    let share = width.saturating_sub(fixed + columns.len().saturating_sub(1) * 2) / auto.max(1);
    let mut at = 0usize;
    let mut out = String::new();
    for (i, column) in columns.iter().enumerate() {
        let extent = column.width.map_or(share.max(6), usize::from);
        let start = at.max(skip);
        let end = (at + extent).min(skip + width);
        if start < end {
            let text = cells.get(i).map(String::as_str).unwrap_or("");
            let clipped = clip_columns(text, start - at, end - start);
            let used = UnicodeWidthStr::width(clipped.as_str());
            out.push_str(&clipped);
            out.push_str(&" ".repeat((end - start).saturating_sub(used)));
        }
        at += extent;
        if i + 1 < columns.len() {
            let start = at.max(skip);
            let end = (at + 2).min(skip + width);
            if start < end {
                out.push_str(&" ".repeat(end - start));
            }
            at += 2;
        }
        if at >= skip + width {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn columns_have_actual_widths_unicode_clipping_and_bounded_padding() {
        let cols = vec![
            TableColumn {
                id: "a".into(),
                label: "A".into(),
                width: Some(4),
                sortable: false,
            },
            TableColumn {
                id: "b".into(),
                label: "B".into(),
                width: Some(u16::MAX),
                sortable: false,
            },
        ];
        let cells = vec!["界界x".into(), "second".into()];
        assert_eq!(table_text(&cols, &cells, 12, 0), "界界  second");
        let far = table_text(&cols, &cells, 12, 60000);
        assert_eq!(far.len(), 12);
        assert!(far.chars().all(|c| c == ' '));
    }

    /// The pre-fix row walk: segment the whole text and collect the selected bytes of `line`.
    fn reference_selected(
        text: &str,
        selection: &std::ops::Range<usize>,
        line: usize,
    ) -> Vec<usize> {
        let mut row = 0;
        let mut out = Vec::new();
        for (byte, raw) in text.grapheme_indices(true) {
            if raw == "\n" {
                row += 1;
            } else if row == line && selection.contains(&byte) {
                out.push(byte);
            }
        }
        out
    }

    #[test]
    fn selected_line_matches_the_whole_text_walk() {
        for text in [
            "",
            "one",
            "one\ntwo\nthree",
            "\n\nx\n",
            "a\tb\n界界\ne\u{301}f",
            "cr\r\nlf\nlone\rcr\r\r\nend",
        ] {
            let bounds: Vec<usize> = (0..=text.len())
                .filter(|i| text.is_char_boundary(*i))
                .collect();
            for &from in &bounds {
                for &to in bounds.iter().filter(|to| **to > from) {
                    let selection = from..to;
                    for line in 0..6 {
                        let got: Vec<usize> = selected_line(text, &selection, line)
                            .into_iter()
                            .flat_map(|(start, row)| {
                                row.grapheme_indices(true).map(move |(i, _)| start + i)
                            })
                            .filter(|byte| selection.contains(byte))
                            .collect();
                        assert_eq!(
                            got,
                            reference_selected(text, &selection, line),
                            "{text:?} {selection:?} line {line}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn selected_line_returns_one_row_and_skips_rows_outside_the_selection() {
        let row = "x".repeat(100);
        let text = vec![row.as_str(); 300].join("\n");
        // Row 2 starts at byte 202; select ten bytes of it.
        let selection = 210..220;
        assert_eq!(
            selected_line(&text, &selection, 2),
            Some((202, row.as_str()))
        );
        // Rows before, after and far past the selection are never handed to the painter.
        for line in [0, 1, 3, 299, 300, 5000] {
            assert_eq!(selected_line(&text, &selection, line), None, "line {line}");
        }
        // A selection ending exactly at a row start does not reach into that row.
        assert_eq!(selected_line(&text, &(150..202), 2), None);
        assert_eq!(selected_line(&text, &(150..203), 2), Some((202, &*row)));
    }
}
