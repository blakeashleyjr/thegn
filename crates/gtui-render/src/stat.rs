use gtui_core::frame::{FieldType, Frame};
use ratatui::style::Style;
use ratatui::widgets::{Block, Borders, Paragraph};

pub struct StatRenderer;

impl StatRenderer {
    pub fn render<'a>(
        frame: &'a Frame,
        title: &str,
        colors: &crate::RenderColors,
    ) -> Paragraph<'a> {
        let mut text = "No Data".to_string();

        if !frame.fields.is_empty() {
            let y_field = frame.fields.iter().find(|f| f.ty == FieldType::Float64);
            if let Some(y) = y_field
                && !y.floats().is_empty()
            {
                // Show the last finite sample; a trailing NaN/inf gap must not
                // replace a valid reading with "NaN"/"inf".
                text = match y.floats().iter().rev().find(|v| v.is_finite()) {
                    Some(val) => format!("{val:.2}"),
                    None => "-".to_string(),
                };
            }
        }

        Paragraph::new(text)
            .style(Style::default().fg(colors.value))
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
    use gtui_core::frame::Field;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::widgets::Widget;

    #[test]
    fn test_stat_render() {
        let field = Field::new("val", FieldType::Float64, vec![1.0, 5.0, 42.0]);
        let frame = Frame::new(vec![field]);

        let p = StatRenderer::render(&frame, "Stat", &crate::RenderColors::default());
        let mut buffer = Buffer::empty(Rect::new(0, 0, 20, 10));
        p.render(buffer.area, &mut buffer);

        // Should render the last value "42.00"
        assert_eq!(buffer.cell((1, 1)).unwrap().symbol(), "4");
        assert_eq!(buffer.cell((2, 1)).unwrap().symbol(), "2");
    }

    #[test]
    fn supplied_value_color_reaches_the_buffer() {
        let frame = Frame::new(vec![Field::new("val", FieldType::Float64, vec![42.0])]);
        let colors = crate::RenderColors {
            value: ratatui::style::Color::Rgb(1, 2, 3),
            ..crate::RenderColors::default()
        };
        let area = Rect::new(0, 0, 12, 5);
        let mut buffer = Buffer::empty(area);
        StatRenderer::render(&frame, "S", &colors).render(area, &mut buffer);
        assert_eq!(buffer.cell((1, 1)).unwrap().fg, colors.value);
    }

    fn rendered(frame: &Frame) -> String {
        let area = Rect::new(0, 0, 20, 3);
        let mut buffer = Buffer::empty(area);
        StatRenderer::render(frame, "S", &crate::RenderColors::default()).render(area, &mut buffer);
        (1..19)
            .map(|x| buffer.cell((x, 1)).unwrap().symbol())
            .collect::<String>()
            .trim_end()
            .to_string()
    }

    #[test]
    fn trailing_non_finite_sample_shows_last_finite_value() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let frame = Frame::new(vec![Field::new(
                "val",
                FieldType::Float64,
                vec![1.0, 42.0, bad],
            )]);
            assert_eq!(rendered(&frame), "42.00", "trailing {bad}");
        }
    }

    #[test]
    fn all_non_finite_samples_show_placeholder() {
        let frame = Frame::new(vec![Field::new(
            "val",
            FieldType::Float64,
            vec![f64::NAN, f64::INFINITY],
        )]);
        assert_eq!(rendered(&frame), "-");
    }
}
