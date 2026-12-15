//! Pure rendering of document models ([`thegn_core::preview`]) into preview
//! lines for the existing Files-preview text path (AF 775).
//!
//! CSV tables and Jupyter notebooks render as aligned text through the same
//! `FilePreview` line list the plain-text route uses — no new render substrate,
//! no graphics. (Image / Mermaid / PDF-page rasters take the graphics path in
//! `crate::graphics` instead.) Kept pure + unit-tested here; the host just
//! feeds the resulting lines to the preview pane.

use thegn_core::preview::{CellKind, CsvTable, Notebook};

/// Column separator in the rendered CSV grid.
const SEP: &str = " │ ";

/// Render a [`CsvTable`] as an aligned text grid: header row, an underline, then
/// data rows. Cells wider than their column are truncated with an ellipsis.
pub fn csv_lines(table: &CsvTable) -> Vec<String> {
    if table.rows.is_empty() {
        return vec!["(empty table)".to_string()];
    }
    let widths = &table.col_widths;
    let mut out = Vec::with_capacity(
        table
            .rows
            .len()
            .min(crate::preview_pane::PREVIEW_MAX_LINES),
    );
    let mut total_bytes = 0;

    let mut iter = table.rows.iter();
    if let Some(header) = iter.next() {
        if !push_csv_line(&mut out, render_row(header, table.cols, widths), &mut total_bytes) {
            return out;
        }
        // Underline the header, matching the grid layout (─ under cells, ┼ under separators).
        if !push_csv_line(
            &mut out,
            render_underline(table.cols, widths),
            &mut total_bytes,
        ) {
            return out;
        }
    }
    for row in iter {
        if out.len() >= crate::preview_pane::PREVIEW_MAX_LINES
            || total_bytes >= crate::preview_pane::PREVIEW_MAX_TOTAL_BYTES
        {
            push_csv_marker(&mut out, &mut total_bytes);
            return out;
        }
        if !push_csv_line(
            &mut out,
            render_row(row, table.cols, widths),
            &mut total_bytes,
        ) {
            return out;
        }
    }
    if table.truncated {
        let line = format!("… (truncated at {} rows)", table.rows.len());
        if !push_csv_line(&mut out, line, &mut total_bytes) {
            return out;
        }
    }
    out
}

/// Replace each control character (tab, a quoted newline, ESC, …) with one
/// space. One char in, one char out keeps the core's column widths exact, and
/// nothing downstream (`bounded_line` expands tabs) can widen the cell later.
fn printable_cell(cell: &str) -> std::borrow::Cow<'_, str> {
    if cell.chars().any(char::is_control) {
        cell.chars()
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect::<String>()
            .into()
    } else {
        cell.into()
    }
}

fn render_row(cells: &[String], cols: usize, widths: &[usize]) -> String {
    let mut line = String::new();
    for c in 0..cols {
        if c > 0 && !append_bounded(&mut line, SEP) {
            break;
        }
        let cell = cells.get(c).map(String::as_str).unwrap_or("");
        let width = widths
            .get(c)
            .copied()
            .unwrap_or(0)
            .min(thegn_core::preview::MAX_COL_WIDTH);
        let cell = pad_or_truncate(&printable_cell(cell), width);
        if !append_bounded(&mut line, &cell) {
            break;
        }
    }
    line
}

fn render_underline(cols: usize, widths: &[usize]) -> String {
    let mut line = String::new();
    for c in 0..cols {
        if c > 0 && !append_bounded(&mut line, "─┼─") {
            break;
        }
        let width = widths
            .get(c)
            .copied()
            .unwrap_or(0)
            .min(thegn_core::preview::MAX_COL_WIDTH);
        for _ in 0..width {
            if !append_bounded(&mut line, "─") {
                return line;
            }
        }
    }
    line
}

/// Append a small rendering fragment, replacing the tail with an ellipsis if
/// the line would exceed the shared preview line budget.
fn append_bounded(line: &mut String, fragment: &str) -> bool {
    let max = crate::preview_pane::PREVIEW_MAX_LINE_BYTES;
    if line.len().saturating_add(fragment.len()) <= max {
        line.push_str(fragment);
        return true;
    }

    let ellipsis = crate::caps::active_glyphs().ellipsis;
    let limit = max.saturating_sub(ellipsis.len());
    let mut boundary = line.len().min(limit);
    while !line.is_char_boundary(boundary) {
        boundary -= 1;
    }
    line.truncate(boundary);
    line.push_str(ellipsis);
    false
}

/// Retain a rendered CSV line, or stop with a marker before exceeding either
/// shared preview cap. Rows are rendered incrementally, so discarded rows do
/// not allocate their padded grid strings.
fn push_csv_line(out: &mut Vec<String>, line: String, total_bytes: &mut usize) -> bool {
    if out.len() < crate::preview_pane::PREVIEW_MAX_LINES
        && (*total_bytes).saturating_add(line.len())
            <= crate::preview_pane::PREVIEW_MAX_TOTAL_BYTES
    {
        *total_bytes += line.len();
        out.push(line);
        true
    } else {
        push_csv_marker(out, total_bytes);
        false
    }
}

fn push_csv_marker(out: &mut Vec<String>, total_bytes: &mut usize) {
    let marker = crate::caps::active_glyphs().ellipsis;
    while out.len() >= crate::preview_pane::PREVIEW_MAX_LINES
        || (*total_bytes).saturating_add(marker.len())
            > crate::preview_pane::PREVIEW_MAX_TOTAL_BYTES
    {
        let Some(dropped) = out.pop() else {
            break;
        };
        *total_bytes -= dropped.len();
    }
    *total_bytes += marker.len();
    out.push(marker.to_string());
}

/// Pad `s` with spaces to display width `w`, or truncate to `w` with a trailing
/// `…` when it is longer. Width is counted in chars (CSV cells are short).
fn pad_or_truncate(s: &str, w: usize) -> String {
    let len = s.chars().count();
    if len == w {
        s.to_string()
    } else if len < w {
        format!("{s}{}", " ".repeat(w - len))
    } else if w == 0 {
        String::new()
    } else {
        let kept: String = s.chars().take(w.saturating_sub(1)).collect();
        format!("{kept}…")
    }
}

/// Render a [`Notebook`] as ordered cells: a header banner per cell, the cell
/// source, and an image-output note for code cells that produced images.
pub fn notebook_lines(nb: &Notebook) -> Vec<String> {
    if nb.cells.is_empty() {
        return vec!["(empty notebook)".to_string()];
    }
    let mut out = Vec::new();
    for (i, cell) in nb.cells.iter().enumerate() {
        if i > 0 && !push_notebook_line(&mut out, "") {
            break;
        }
        let banner = match cell.kind {
            CellKind::Code => format!("── In [{}] ──────── code", i + 1),
            CellKind::Markdown => format!("── [{}] ─────────── markdown", i + 1),
            CellKind::Raw => format!("── [{}] ─────────── raw", i + 1),
        };
        if !push_notebook_line(&mut out, &banner) {
            break;
        }
        let mut truncated = false;
        for line in cell.source.split('\n') {
            if !push_notebook_line(&mut out, line) {
                truncated = true;
                break;
            }
        }
        if truncated {
            break;
        }
        if cell.image_outputs > 0 {
            let n = cell.image_outputs;
            let plural = if n == 1 { "" } else { "s" };
            let note = format!("   [{n} image output{plural} — shown via graphics]");
            if !push_notebook_line(&mut out, &note) {
                break;
            }
        }
    }
    out
}

/// Append a normalized line, replacing the last retained content line with a
/// diagnostic marker if another line would exceed the shared preview cap.
fn push_notebook_line(out: &mut Vec<String>, line: &str) -> bool {
    if out.len() < crate::preview_pane::PREVIEW_MAX_LINES {
        out.push(crate::preview_pane::bounded_line(line));
        true
    } else {
        if let Some(last) = out.last_mut() {
            *last = format!(
                "{} (truncated at {} lines)",
                crate::caps::active_glyphs().ellipsis,
                crate::preview_pane::PREVIEW_MAX_LINES
            );
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn csv_renders_aligned_header_underline_and_rows() {
        let t = CsvTable::parse(Path::new("a.csv"), "name,age\nalice,30\nbob,7\n");
        let lines = csv_lines(&t);
        // header, underline, 2 data rows
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], "name  │ age");
        assert!(lines[1].contains('┼'), "header underline uses ┼ joins");
        assert_eq!(lines[2], "alice │ 30 ");
        assert_eq!(lines[3], "bob   │ 7  ");
    }

    #[test]
    fn csv_pads_short_cells_to_column_width() {
        let t = CsvTable::parse(Path::new("a.csv"), "hi\nhello world\n");
        // col width = max(2, 11) = 11 → "hi" padded to 11.
        let lines = csv_lines(&t);
        assert_eq!(lines[0], "hi         ");
    }

    #[test]
    fn csv_truncates_cell_wider_than_capped_column() {
        // A cell >MAX_COL_WIDTH (40): the column caps at 40 and the cell is
        // truncated to 39 chars + an ellipsis.
        let long = "x".repeat(60);
        let t = CsvTable::parse(Path::new("a.csv"), &format!("{long}\n"));
        let lines = csv_lines(&t);
        assert_eq!(lines[0].chars().count(), 40);
        assert!(lines[0].ends_with('…'));
    }

    /// Regression (THE-3502): a tab inside a quoted cell was measured as one
    /// char but expanded to four spaces by `bounded_line`, shifting every later
    /// column. Control characters must render one column wide.
    #[test]
    fn csv_control_chars_in_cells_keep_columns_aligned() {
        let t = CsvTable::parse(Path::new("a.csv"), "a,b\n\"x\ty\",z\n\"p\nq\",r\nplain,s\n");
        let lines: Vec<String> = csv_lines(&t)
            .iter()
            .map(|l| crate::preview_pane::bounded_line(l))
            .collect();
        assert_eq!(lines[2], "x y   │ z");
        assert_eq!(lines[3], "p q   │ r");
        let sep_col = |l: &str| l.chars().position(|c| c == '│');
        for line in [&lines[0], &lines[2], &lines[3], &lines[4]] {
            assert_eq!(sep_col(line), sep_col(&lines[4]), "{lines:?}");
        }
    }

    #[test]
    fn csv_empty_is_placeholder() {
        let t = CsvTable::parse(Path::new("a.csv"), "");
        assert_eq!(csv_lines(&t), vec!["(empty table)".to_string()]);
    }

    #[test]
    fn csv_ragged_rows_stop_rendering_at_total_byte_budget() {
        let cols = 1_000;
        let mut input = format!("{}{}\n", "x".repeat(40), ",".repeat(cols - 1));
        input.push_str(&"x\n".repeat(1_500));
        let table = CsvTable::parse(Path::new("ragged.csv"), &input);

        let lines = csv_lines(&table);
        let total_bytes: usize = lines.iter().map(String::len).sum();

        assert!(total_bytes <= crate::preview_pane::PREVIEW_MAX_TOTAL_BYTES);
        assert!(lines.len() < table.rows.len() + 2);
        assert_eq!(
            lines.last().map(String::as_str),
            Some(crate::caps::active_glyphs().ellipsis)
        );
    }

    #[test]
    fn notebook_renders_cells_in_order_with_banners() {
        let nb = Notebook::parse(
            "{\"cells\":[\
             {\"cell_type\":\"markdown\",\"source\":\"# Title\"},\
             {\"cell_type\":\"code\",\"source\":\"print(1)\",\"outputs\":[]}]}",
        )
        .unwrap();
        let lines = notebook_lines(&nb);
        assert!(lines[0].contains("markdown"));
        assert_eq!(lines[1], "# Title");
        assert_eq!(lines[2], ""); // blank between cells
        assert!(lines[3].contains("In [2]") && lines[3].contains("code"));
        assert_eq!(lines[4], "print(1)");
    }

    #[test]
    fn notebook_notes_image_outputs() {
        let nb = Notebook::parse(
            "{\"cells\":[{\"cell_type\":\"code\",\"source\":\"plot()\",\"outputs\":[\
             {\"data\":{\"image/png\":\"x\"}}]}]}",
        )
        .unwrap();
        let lines = notebook_lines(&nb);
        assert!(lines.last().unwrap().contains("1 image output"));
    }

    #[test]
    fn notebook_empty_is_placeholder() {
        let nb = Notebook { cells: vec![] };
        assert_eq!(notebook_lines(&nb), vec!["(empty notebook)".to_string()]);
    }

    #[test]
    fn notebook_caps_source_lines_and_marks_truncation() {
        let source = std::iter::repeat_n("x", 60_000)
            .collect::<Vec<_>>()
            .join("\\n");
        let json = format!(r#"{{"cells":[{{"cell_type":"markdown","source":"{source}"}}]}}"#);
        let nb = Notebook::parse(&json).unwrap();

        let lines = notebook_lines(&nb);
        assert!(lines.len() <= crate::preview_pane::PREVIEW_MAX_LINES);
        assert!(
            lines
                .last()
                .unwrap()
                .starts_with(crate::caps::active_glyphs().ellipsis)
        );
        assert!(lines.last().unwrap().contains("truncated at 50000 lines"));
    }
}
