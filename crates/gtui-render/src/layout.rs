//! Dashboard grid → terminal `Rect` layout.
//!
//! Panels place onto a 24-column Grafana-style grid (`GridPos` in grid cells).
//! We scale both axes proportionally so the dashboard fills the available tile
//! area: column width = `area.width / 24`, row height = `area.height /
//! total_grid_rows`. Every rect is clamped to `area` so an over-tall dashboard
//! degrades gracefully instead of drawing out of bounds.

use gtui_core::dashboard::{GridPos, Panel};
use ratatui::layout::Rect;

pub const GRID_COLS: u32 = 24;

/// Total grid rows a dashboard occupies (max `y + h`), min 1.
pub fn grid_rows(panels: &[Panel]) -> u32 {
    panels
        .iter()
        .map(|p| p.grid_pos.y.saturating_add(p.grid_pos.h))
        .max()
        .unwrap_or(1)
        .max(1)
}

/// Map one `GridPos` to a terminal `Rect` inside `area`, given the dashboard's
/// total grid-row span. Always within `area` bounds.
pub fn panel_rect(area: Rect, gp: &GridPos, total_rows: u32) -> Rect {
    let col_w = f64::from(area.width) / f64::from(GRID_COLS);
    let row_h = f64::from(area.height) / f64::from(total_rows.max(1));

    // Round the edges, not the sizes: adjacent panels then share an exact
    // boundary (no 1-cell gap or overlap from independently rounded x and w).
    let edge = |origin: u16, cell: u32, size: f64, limit: u16| -> u16 {
        let off = (f64::from(cell) * size).round().min(f64::from(u16::MAX)) as u16;
        origin.saturating_add(off).min(limit)
    };
    let x0 = edge(area.x, gp.x, col_w, area.right());
    let x1 = edge(area.x, gp.x.saturating_add(gp.w), col_w, area.right());
    let y0 = edge(area.y, gp.y, row_h, area.bottom());
    let y1 = edge(area.y, gp.y.saturating_add(gp.h), row_h, area.bottom());
    Rect {
        x: x0,
        y: y0,
        width: x1.saturating_sub(x0),
        height: y1.saturating_sub(y0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtui_core::dashboard::{GridPos, Panel, Target};

    fn panel(x: u32, y: u32, w: u32, h: u32) -> Panel {
        Panel {
            id: 1,
            title: "p".into(),
            panel_type: "stat".into(),
            datasource: "host".into(),
            grid_pos: GridPos { x, y, w, h },
            targets: vec![Target {
                ref_id: "A".into(),
                expr: "x".into(),
                ..Target::default()
            }],
        }
    }

    #[test]
    fn full_width_spans_the_area() {
        let area = Rect::new(0, 0, 48, 16);
        let r = panel_rect(
            area,
            &GridPos {
                x: 0,
                y: 0,
                w: 24,
                h: 16,
            },
            16,
        );
        assert_eq!(r.x, 0);
        assert_eq!(r.width, 48);
        assert_eq!(r.height, 16);
    }

    #[test]
    fn half_width_is_roughly_half() {
        let area = Rect::new(0, 0, 48, 16);
        let left = panel_rect(
            area,
            &GridPos {
                x: 0,
                y: 0,
                w: 12,
                h: 8,
            },
            16,
        );
        let right = panel_rect(
            area,
            &GridPos {
                x: 12,
                y: 0,
                w: 12,
                h: 8,
            },
            16,
        );
        assert_eq!(left.width, 24);
        assert_eq!(right.x, 24);
        assert_eq!(right.width, 24);
    }

    #[test]
    fn overflowing_position_clamps_to_zero_size_not_panic() {
        let area = Rect::new(0, 0, 48, 16);
        // y far past the grid ⇒ y clamps to the bottom, height 0.
        let r = panel_rect(
            area,
            &GridPos {
                x: 0,
                y: 100,
                w: 24,
                h: 8,
            },
            16,
        );
        assert!(r.y <= area.bottom());
        assert_eq!(r.height, 0);
    }

    #[test]
    fn adjacent_panels_share_an_exact_edge() {
        // 50 columns: 3 grid cols = 6.25 cells, so rounding x and w
        // separately left a gap (ended at 12, neighbour began at 13).
        let area = Rect::new(0, 0, 50, 16);
        let gp = |x, w| GridPos { x, y: 0, w, h: 16 };
        let left = panel_rect(area, &gp(3, 3), 16);
        let right = panel_rect(area, &gp(6, 3), 16);
        assert_eq!(left.x + left.width, right.x);

        let offset_area = Rect::new(10, 5, 50, 16);
        let upper = panel_rect(
            offset_area,
            &GridPos {
                x: 0,
                y: 3,
                w: 24,
                h: 3,
            },
            12,
        );
        let lower = panel_rect(
            offset_area,
            &GridPos {
                x: 0,
                y: 6,
                w: 24,
                h: 3,
            },
            12,
        );
        assert_eq!(upper.y + upper.height, lower.y);

        for w in 20..120u16 {
            let area = Rect::new(0, 0, w, 16);
            let mut end = 0;
            for x in (0..24).step_by(3) {
                let r = panel_rect(area, &gp(x, 3), 16);
                assert_eq!(r.x, end, "width {w} x {x}");
                end = r.x + r.width;
            }
            assert_eq!(end, w);
        }
    }

    #[test]
    fn zero_area_yields_zero_rect() {
        let area = Rect::new(0, 0, 0, 0);
        let r = panel_rect(
            area,
            &GridPos {
                x: 0,
                y: 0,
                w: 24,
                h: 8,
            },
            16,
        );
        assert_eq!(r.width, 0);
        assert_eq!(r.height, 0);
    }

    #[test]
    fn grid_rows_is_max_y_plus_h() {
        let panels = vec![panel(0, 0, 12, 8), panel(0, 8, 24, 6)];
        assert_eq!(grid_rows(&panels), 14);
        assert_eq!(grid_rows(&[]), 1);
    }

    #[test]
    fn grid_rows_saturates_adversarial_position() {
        assert_eq!(grid_rows(&[panel(0, u32::MAX, 1, u32::MAX)]), u32::MAX);
    }
}
