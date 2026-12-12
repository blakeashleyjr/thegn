use gtui_core::frame::{FieldType, Frame};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};

pub struct LogsRenderer;

impl LogsRenderer {
    /// Build the logs widget for a panel `rows` tall and `width` wide. Frames
    /// carry log lines sorted in ascending time order, so the panel shows the
    /// newest lines that fit inside the border (oldest of them on top, like
    /// `tail`).
    /// Only those lines can ever be visible (no scroll state), so only those
    /// are built; each borrows from `frame` and is clipped to the width budget.
    pub fn render<'a>(
        frame: &'a Frame,
        title: &str,
        rows: usize,
        width: usize,
        colors: &crate::RenderColors,
    ) -> Paragraph<'a> {
        let mut lines = Vec::new();

        if !frame.fields.is_empty() {
            let str_field = frame.fields.iter().find(|f| f.ty == FieldType::String);

            if let Some(s_field) = str_field {
                let budget = crate::clip_budget(width);
                let strings = s_field.strings();
                // The border takes the top and bottom rows.
                let visible = rows.saturating_sub(2);
                let newest = &strings[strings.len().saturating_sub(visible)..];
                for val_str in newest {
                    lines.push(Line::from(vec![Span::styled(
                        crate::clip_chars(val_str, budget),
                        Style::default().fg(colors.text),
                    )]));
                }
            } else {
                lines.push(Line::from("No string field found for logs"));
            }
        } else {
            lines.push(Line::from("No Data"));
        }

        Paragraph::new(lines).block(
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
    use gtui_core::frame::Field;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::widgets::Widget;

    #[test]
    fn test_logs_render() {
        let field = Field::new_str("line", vec!["hello".into(), "world".into()]);
        let frame = Frame::new(vec![field]);

        let p = LogsRenderer::render(&frame, "Logs", 10, 40, &crate::RenderColors::default());
        let mut buffer = Buffer::empty(Rect::new(0, 0, 40, 10));
        p.render(buffer.area, &mut buffer);

        // First log line "hello" drawn inside the border (row 1, col 1+).
        assert_eq!(buffer.cell((1, 1)).unwrap().symbol(), "h");
        assert_eq!(buffer.cell((2, 1)).unwrap().symbol(), "e");
    }

    /// The pre-borrow implementation (every visible line cloned, no
    /// clipping), showing the newest lines that fit inside the border.
    fn reference(frame: &Frame, area: Rect) -> Buffer {
        let mut lines = Vec::new();
        let f = frame
            .fields
            .iter()
            .find(|f| f.ty == FieldType::String)
            .unwrap();
        let strings = f.strings();
        let visible = (area.height as usize).saturating_sub(2);
        for v in strings[strings.len().saturating_sub(visible)..]
            .iter()
            .cloned()
        {
            lines.push(Line::from(vec![Span::styled(
                v,
                Style::default().fg(crate::RenderColors::default().text),
            )]));
        }
        let p = Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(crate::RenderColors::default().border))
                .title_style(Style::default().fg(crate::RenderColors::default().title))
                .title("L"),
        );
        let mut b = Buffer::empty(area);
        p.render(area, &mut b);
        b
    }

    #[test]
    fn viewport_output_matches_full_materialisation() {
        let long = "x".repeat(5000);
        let mut vals: Vec<String> = (0..500).map(|i| format!("line {i} 日本語")).collect();
        vals[499] = long;
        let frame = Frame::new(vec![Field::new_str("l", vals)]);
        for (w, h) in [(40u16, 10u16), (7, 3), (80, 24), (2, 2)] {
            let area = Rect::new(0, 0, w, h);
            let mut got = Buffer::empty(area);
            LogsRenderer::render(
                &frame,
                "L",
                h as usize,
                w as usize,
                &crate::RenderColors::default(),
            )
            .render(area, &mut got);
            assert_eq!(got, reference(&frame, area), "{w}x{h}");
        }
    }

    #[test]
    fn ascending_frames_show_the_newest_lines() {
        let frame = Frame::new(vec![Field::new_str(
            "line",
            vec!["oldest".into(), "middle".into(), "newest".into()],
        )]);
        // Four rows: two border rows leave room for the two newest lines.
        let area = Rect::new(0, 0, 12, 4);
        let mut buffer = Buffer::empty(area);
        LogsRenderer::render(&frame, "L", 4, 12, &crate::RenderColors::default())
            .render(area, &mut buffer);
        let row = |y: u16| -> String {
            (1..7)
                .map(|x| buffer.cell((x, y)).unwrap().symbol().to_string())
                .collect()
        };
        assert_eq!(row(1), "middle");
        assert_eq!(row(2), "newest");
    }

    #[test]
    fn supplied_text_color_reaches_the_buffer() {
        let frame = Frame::new(vec![Field::new_str("line", vec!["hello".into()])]);
        let colors = crate::RenderColors {
            text: ratatui::style::Color::Rgb(1, 2, 3),
            ..crate::RenderColors::default()
        };
        let area = Rect::new(0, 0, 12, 5);
        let mut buffer = Buffer::empty(area);
        LogsRenderer::render(&frame, "L", 5, 12, &colors).render(area, &mut buffer);
        assert_eq!(buffer.cell((1, 1)).unwrap().fg, colors.text);
    }
}
