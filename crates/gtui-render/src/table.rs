use gtui_core::frame::Frame;
use ratatui::style::Style;
use ratatui::widgets::{Block, Borders, Row, Table};
use std::borrow::Cow;

pub struct TableRenderer;

impl TableRenderer {
    /// Build the table for a panel `rows` tall and `width` wide. Only the first
    /// `rows` data rows can be visible (no scroll state), so only those are
    /// built; text cells borrow from `frame` and are clipped to the width budget.
    pub fn render<'a>(
        frame: &'a Frame,
        title: &str,
        rows: usize,
        width: usize,
        colors: &crate::RenderColors,
    ) -> Table<'a> {
        let budget = crate::clip_budget(width);
        // Header names are clipped like data cells so a huge field name cannot
        // make layout cost proportional to its length.
        let headers: Vec<&str> = frame
            .fields
            .iter()
            .map(|f| crate::clip_chars(&f.name, budget))
            .collect();

        let mut out_rows = Vec::new();
        if !frame.fields.is_empty() {
            // Find max length among all series
            let max_len = frame.fields.iter().map(|f| f.len()).max().unwrap_or(0);

            for i in 0..max_len.min(rows) {
                let row_data: Vec<Cow<'a, str>> = frame
                    .fields
                    .iter()
                    .map(|field| match field.cell_str(i) {
                        Cow::Borrowed(s) => Cow::Borrowed(crate::clip_chars(s, budget)),
                        Cow::Owned(s) => Cow::Owned(crate::clip_chars(&s, budget).to_string()),
                    })
                    .collect();
                out_rows.push(Row::new(row_data));
            }
        }

        // Just use proportional widths for MVP
        let widths: Vec<ratatui::layout::Constraint> = headers
            .iter()
            .map(|_| ratatui::layout::Constraint::Ratio(1, headers.len() as u32))
            .collect();

        Table::new(out_rows, widths)
            .header(Row::new(headers).style(Style::default().fg(colors.header)))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(colors.border))
                    .title_style(Style::default().fg(colors.title))
                    .title(title.to_string()),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtui_core::frame::{Field, FieldType};
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::widgets::Widget;

    #[test]
    fn test_table_render() {
        let field = Field::new("val", FieldType::Float64, vec![1.0, 5.0]);
        let frame = Frame::new(vec![field]);

        let t = TableRenderer::render(&frame, "Table", 10, 40, &crate::RenderColors::default());
        let mut buffer = Buffer::empty(Rect::new(0, 0, 40, 10));
        t.render(buffer.area, &mut buffer);

        // Header
        assert_eq!(buffer.cell((1, 1)).unwrap().symbol(), "v");
        assert_eq!(buffer.cell((2, 1)).unwrap().symbol(), "a");
        assert_eq!(buffer.cell((3, 1)).unwrap().symbol(), "l");
    }

    /// The pre-borrow implementation: every row and cell materialised.
    fn reference(frame: &Frame, area: Rect) -> Buffer {
        let headers: Vec<String> = frame.fields.iter().map(|f| f.name.clone()).collect();
        let max_len = frame.fields.iter().map(|f| f.len()).max().unwrap_or(0);
        let rows: Vec<Row> = (0..max_len)
            .map(|i| Row::new(frame.fields.iter().map(|f| f.cell(i)).collect::<Vec<_>>()))
            .collect();
        let widths: Vec<ratatui::layout::Constraint> = headers
            .iter()
            .map(|_| ratatui::layout::Constraint::Ratio(1, headers.len() as u32))
            .collect();
        let t = Table::new(rows, widths)
            .header(
                Row::new(headers).style(Style::default().fg(crate::RenderColors::default().header)),
            )
            .block(Block::default().borders(Borders::ALL).title("T"));
        let mut b = Buffer::empty(area);
        t.render(area, &mut b);
        b
    }

    #[test]
    fn viewport_output_matches_full_materialisation() {
        let n = 400;
        let frame = Frame::new(vec![
            Field::new(
                "n",
                FieldType::Float64,
                (0..n).map(|i| i as f64 / 3.0).collect(),
            ),
            // ragged: shorter column
            Field::new_str("s", (0..n / 2).map(|i| format!("row {i} 日本")).collect()),
            Field::new_str("long", vec!["y".repeat(9000); n]),
            Field::new_str(&"h".repeat(9000), vec!["z".to_string(); n]),
        ]);
        for (w, h) in [(60u16, 12u16), (9, 4), (120, 30), (3, 3)] {
            let area = Rect::new(0, 0, w, h);
            let mut got = Buffer::empty(area);
            TableRenderer::render(
                &frame,
                "T",
                h as usize,
                w as usize,
                &crate::RenderColors::default(),
            )
            .render(area, &mut got);
            assert_eq!(got, reference(&frame, area), "{w}x{h}");
        }
    }

    #[test]
    fn supplied_header_color_reaches_the_buffer() {
        let frame = Frame::new(vec![Field::new("val", FieldType::Float64, vec![1.0])]);
        let colors = crate::RenderColors {
            header: ratatui::style::Color::Rgb(1, 2, 3),
            ..crate::RenderColors::default()
        };
        let area = Rect::new(0, 0, 12, 5);
        let mut buffer = Buffer::empty(area);
        TableRenderer::render(&frame, "T", 2, 12, &colors).render(area, &mut buffer);
        assert_eq!(buffer.cell((1, 1)).unwrap().fg, colors.header);
    }

    #[test]
    fn huge_header_name_is_clipped_to_the_width_budget() {
        let name = "h".repeat(1 << 20);
        let frame = Frame::new(vec![Field::new(&name, FieldType::Float64, vec![1.0])]);
        let t = TableRenderer::render(&frame, "T", 3, 20, &crate::RenderColors::default());
        let colors = crate::RenderColors::default();
        let expected = Table::new(
            vec![Row::new(vec!["1"])],
            vec![ratatui::layout::Constraint::Ratio(1, 1)],
        )
        .header(
            Row::new(vec!["h".repeat(crate::clip_budget(20))])
                .style(Style::default().fg(colors.header)),
        )
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(colors.border))
                .title_style(Style::default().fg(colors.title))
                .title("T".to_string()),
        );
        assert_eq!(t, expected);
    }
}
