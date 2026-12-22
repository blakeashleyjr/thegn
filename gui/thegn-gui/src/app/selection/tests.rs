use super::*;
use thegn_term::select::AbsPoint;

#[test]
fn the_drawn_cell_round_trips_and_starts_unset() {
    let d = DrawnCell::default();
    assert_eq!(d.get(), None);
    d.set((9.5, 19.0));
    assert_eq!(d.get(), Some((9.5, 19.0)));
}

#[test]
fn rapid_presses_on_one_cell_count_up_and_wrap() {
    let mut t = ClickTracker::default();
    let t0 = Instant::now();
    assert_eq!(t.register(t0, (1, 1)), 1);
    assert_eq!(t.register(t0 + Duration::from_millis(100), (1, 1)), 2);
    assert_eq!(t.register(t0 + Duration::from_millis(200), (1, 1)), 3);
    assert_eq!(
        t.register(t0 + Duration::from_millis(300), (1, 1)),
        1,
        "a fourth starts over"
    );
    let t1 = t0 + Duration::from_secs(5);
    assert_eq!(t.register(t1, (1, 1)), 1, "too slow");
    assert_eq!(
        t.register(t1 + Duration::from_millis(50), (1, 2)),
        1,
        "another cell"
    );
}

#[test]
fn the_press_kind_follows_the_click_count_and_alt() {
    assert_eq!(kind_for(1, false), SelectionKind::Simple);
    assert_eq!(kind_for(2, false), SelectionKind::Semantic);
    assert_eq!(kind_for(3, false), SelectionKind::Lines);
    assert_eq!(kind_for(1, true), SelectionKind::Block);
    assert_eq!(
        kind_for(2, true),
        SelectionKind::Semantic,
        "alt does not turn a word into a block"
    );
}

#[test]
fn locate_clamps_columns_keeps_one_row_of_overshoot_and_picks_the_half() {
    let at = |x, y| locate(x, y, (100.0, 50.0), (10.0, 20.0), 10, 40);
    assert_eq!(
        at(100.0, 50.0),
        CellHit {
            row: 0,
            col: 0,
            side: CellSide::Left
        }
    );
    assert_eq!(at(107.0, 50.0).side, CellSide::Right);
    assert_eq!(
        at(124.0, 90.0),
        CellHit {
            row: 2,
            col: 2,
            side: CellSide::Left
        }
    );
    assert_eq!(
        at(10.0, 50.0),
        CellHit {
            row: 0,
            col: 0,
            side: CellSide::Left
        },
        "left of the grid"
    );
    assert_eq!(
        at(900.0, 50.0),
        CellHit {
            row: 0,
            col: 39,
            side: CellSide::Right
        },
        "right of the grid"
    );
    assert_eq!(at(110.0, -500.0).row, -1, "far above");
    assert_eq!(at(110.0, 5000.0).row, 10, "far below");
}

#[test]
fn autoscroll_speeds_up_with_distance_and_stops_inside() {
    assert_eq!(autoscroll_lines(150.0, 100.0, 400.0, 20.0), 0);
    assert_eq!(autoscroll_lines(95.0, 100.0, 400.0, 20.0), 1);
    assert_eq!(autoscroll_lines(60.0, 100.0, 400.0, 20.0), 3);
    assert_eq!(autoscroll_lines(-900.0, 100.0, 400.0, 20.0), AUTOSCROLL_MAX);
    assert_eq!(autoscroll_lines(405.0, 100.0, 400.0, 20.0), -1);
    assert_eq!(
        autoscroll_lines(400.0, 100.0, 400.0, 20.0),
        -1,
        "the bottom edge is outside"
    );
}

#[test]
fn an_absolute_range_maps_to_the_viewport_and_scrolls_with_it() {
    let sel = SelectionRange {
        start: AbsPoint::new(-2, 4),
        end: AbsPoint::new(0, 2),
        block: false,
    };
    // Live view of 4 rows: lines 0..3.
    assert_eq!(
        selection_cells(&sel, 4, 10, 0),
        vec![CellRange {
            row: 0,
            start: 0,
            end: 3
        }]
    );
    // Scrolled back 3: lines -3..0 at rows 0..3.
    assert_eq!(
        selection_cells(&sel, 4, 10, 3),
        vec![
            CellRange {
                row: 1,
                start: 4,
                end: 10
            },
            CellRange {
                row: 2,
                start: 0,
                end: 10
            },
            CellRange {
                row: 3,
                start: 0,
                end: 3
            },
        ]
    );
    let block = SelectionRange {
        block: true,
        start: AbsPoint::new(-1, 2),
        end: AbsPoint::new(0, 5),
    };
    assert_eq!(
        selection_cells(&block, 4, 10, 1),
        vec![
            CellRange {
                row: 0,
                start: 2,
                end: 6
            },
            CellRange {
                row: 1,
                start: 2,
                end: 6
            }
        ]
    );
}

#[test]
fn the_screen_text_joins_wrapped_rows_and_trims_blanks() {
    let p = crate::net::PaneTerm::new(4, 6);
    p.feed(b"abcdefgh\r\nxy  ");
    p.publish();
    let mut snap = RichSnapshot::default();
    p.lock().rich_snapshot_into(&mut snap);
    assert_eq!(snapshot_text(&snap), "abcdefgh\nxy");
}
