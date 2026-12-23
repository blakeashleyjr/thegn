//! Tests for the fidelity API. Every case feeds real escape sequences into an
//! [`AlacrittyEmulator`] and asserts what the new accessors report.

use super::*;
use crate::damage::DamagedLine;
use crate::modes::CursorShape;
use crate::rich::{CellFlags, UnderlineKind};

fn emu(rows: u16, cols: u16, history: usize) -> AlacrittyEmulator {
    AlacrittyEmulator::new(rows, cols, history)
}

fn rich(e: &AlacrittyEmulator) -> RichSnapshot {
    let mut s = RichSnapshot::default();
    assert!(e.rich_snapshot_into(&mut s));
    s
}

/// A displayed row as text, trailing blanks trimmed.
fn row_text(s: &RichSnapshot, row: usize) -> String {
    s.row(row)
        .iter()
        .map(|c| c.ch)
        .collect::<String>()
        .trim_end()
        .to_string()
}

fn screen(e: &AlacrittyEmulator) -> Vec<String> {
    let s = rich(e);
    (0..s.rows).map(|r| row_text(&s, r)).collect()
}

// ---- 1. rich snapshot --------------------------------------------------

#[test]
fn rich_cells_carry_every_sgr_attribute() {
    let mut e = emu(4, 40, 0);
    // bold, dim, italic, inverse, hidden, strikeout, each on its own cell.
    e.advance(b"\x1b[1mB\x1b[0m\x1b[2mD\x1b[0m\x1b[3mI\x1b[0m\x1b[7mV\x1b[0m\x1b[8mH\x1b[0m\x1b[9mS\x1b[0mp");
    let s = rich(&e);
    let want = [
        CellFlags::BOLD,
        CellFlags::DIM,
        CellFlags::ITALIC,
        CellFlags::INVERSE,
        CellFlags::HIDDEN,
        CellFlags::STRIKEOUT,
    ];
    for (col, flag) in want.iter().enumerate() {
        let c = s.get(0, col).unwrap();
        assert!(c.flags.contains(*flag), "col {col}: {:?}", c.flags);
        assert_eq!(
            c.flags.bits().count_ones(),
            1,
            "only that flag at col {col}"
        );
    }
    assert_eq!(s.get(0, 6).unwrap().flags, CellFlags::empty());
    assert_eq!(s.get(0, 0).unwrap().ch, 'B');
    // Hidden keeps its glyph for the renderer to blank.
    assert_eq!(s.get(0, 4).unwrap().ch, 'H');
}

#[test]
fn underline_kinds_and_colours() {
    let mut e = emu(2, 40, 0);
    e.advance(
        b"\x1b[4ms\x1b[0m\x1b[4:2md\x1b[0m\x1b[4:3mc\x1b[0m\x1b[4:4mt\x1b[0m\x1b[4:5ma\x1b[0mn\
          \x1b[4m\x1b[58;2;10;20;30mR\x1b[58;5;9mI\x1b[59mX",
    );
    let s = rich(&e);
    let kinds: Vec<_> = (0..9)
        .map(|c| s.get(0, c).unwrap().flags.underline())
        .collect();
    assert_eq!(
        kinds,
        [
            UnderlineKind::Single,
            UnderlineKind::Double,
            UnderlineKind::Curly,
            UnderlineKind::Dotted,
            UnderlineKind::Dashed,
            UnderlineKind::None,
            UnderlineKind::Single,
            UnderlineKind::Single,
            UnderlineKind::Single,
        ]
    );
    assert_eq!(s.get(0, 0).unwrap().underline_color, CellColor::Default);
    assert_eq!(
        s.get(0, 6).unwrap().underline_color,
        CellColor::Rgb(10, 20, 30)
    );
    assert_eq!(s.get(0, 7).unwrap().underline_color, CellColor::Indexed(9));
    assert_eq!(s.get(0, 8).unwrap().underline_color, CellColor::Default);
}

#[test]
fn colours_cover_default_ansi_bright_256_and_truecolor() {
    let mut e = emu(2, 40, 0);
    e.advance(b"a\x1b[31mb\x1b[91mc\x1b[38;5;200md\x1b[38;2;1;2;3;48;2;4;5;6me\x1b[0m\x1b[44mf");
    let s = rich(&e);
    let fg = |c| s.get(0, c).unwrap().fg;
    assert_eq!(fg(0), CellColor::Default);
    assert_eq!(fg(1), CellColor::Indexed(1));
    assert_eq!(fg(2), CellColor::Indexed(9));
    assert_eq!(fg(3), CellColor::Indexed(200));
    assert_eq!(fg(4), CellColor::Rgb(1, 2, 3));
    assert_eq!(s.get(0, 4).unwrap().bg, CellColor::Rgb(4, 5, 6));
    assert_eq!(s.get(0, 5).unwrap().bg, CellColor::Indexed(4));
    assert_eq!(s.get(0, 0).unwrap().bg, CellColor::Default);
}

#[test]
fn wide_glyphs_spacers_and_wraps_are_flagged() {
    let mut e = emu(3, 5, 0);
    e.advance("a漢b".as_bytes());
    let s = rich(&e);
    assert!(s.get(0, 1).unwrap().flags.contains(CellFlags::WIDE));
    assert_eq!(s.get(0, 1).unwrap().ch, '漢');
    assert!(s.get(0, 2).unwrap().flags.contains(CellFlags::WIDE_SPACER));
    assert!(!s.get(0, 3).unwrap().flags.contains(CellFlags::WIDE));

    // A wide glyph that does not fit in the last column leaves a leading
    // spacer there and wraps; the row is marked as soft-wrapped.
    let mut e = emu(3, 5, 0);
    e.advance("abcd漢".as_bytes());
    let s = rich(&e);
    assert!(
        s.get(0, 4)
            .unwrap()
            .flags
            .contains(CellFlags::LEADING_WIDE_SPACER)
    );
    assert!(s.get(0, 4).unwrap().flags.contains(CellFlags::WRAPLINE));
    assert_eq!(s.get(1, 0).unwrap().ch, '漢');

    // Plain overflow wraps with WRAPLINE on the last cell only.
    let mut e = emu(3, 4, 0);
    e.advance(b"abcdef");
    let s = rich(&e);
    assert!(s.get(0, 3).unwrap().flags.contains(CellFlags::WRAPLINE));
    assert!(!s.get(0, 2).unwrap().flags.contains(CellFlags::WRAPLINE));
    assert!(!s.get(1, 1).unwrap().flags.contains(CellFlags::WRAPLINE));
}

#[test]
fn combining_marks_live_in_the_side_table() {
    let mut e = emu(2, 10, 0);
    // e + acute, then plain x, then a + two marks.
    e.advance("e\u{301}xa\u{308}\u{323}".as_bytes());
    let s = rich(&e);
    assert_eq!(s.get(0, 0).unwrap().ch, 'e');
    assert!(s.get(0, 0).unwrap().flags.contains(CellFlags::HAS_MARKS));
    assert_eq!(s.marks(0, 0), &['\u{301}']);
    assert!(s.marks(0, 1).is_empty());
    assert!(!s.get(0, 1).unwrap().flags.contains(CellFlags::HAS_MARKS));
    assert_eq!(s.marks(0, 2), &['\u{308}', '\u{323}']);
    assert!(
        s.marks(9, 9).is_empty(),
        "out of range is empty, not a panic"
    );
}

#[test]
fn rich_snapshot_reports_display_offset_history_and_cursor() {
    let mut e = emu(3, 10, 100);
    for i in 1..=8 {
        e.advance(format!("line{i}\r\n").as_bytes());
    }
    let live = rich(&e);
    assert_eq!((live.display_offset, live.history_len), (0, 6));
    assert_eq!(row_text(&live, 0), "line7");
    assert!(live.cursor_visible);

    e.scroll_up(2);
    let back = rich(&e);
    assert_eq!(back.display_offset, 2);
    assert_eq!(
        row_text(&back, 0),
        "line5",
        "scrolled view shows older rows"
    );
    assert_eq!(back.history_len, 6);

    // The cursor is latched in the same lock, like the legacy path.
    e.scroll_reset();
    rich(&e);
    e.advance(b"more");
    assert_ne!(e.snapshot_cursor(), e.cursor());
}

#[test]
fn rich_snapshot_resizes_with_the_grid() {
    let mut e = emu(4, 20, 0);
    let mut s = RichSnapshot::default();
    assert!(e.rich_snapshot_into(&mut s));
    assert_eq!((s.rows, s.cols, s.cells.len()), (4, 20, 80));
    e.resize(2, 10);
    assert!(e.rich_snapshot_into(&mut s));
    assert_eq!((s.rows, s.cols, s.cells.len()), (2, 10, 20));
    assert!(s.get(2, 0).is_none() && s.get(0, 10).is_none() && s.row(5).is_empty());
}

/// The perf contract: refilling a big snapshot must not allocate per cell. A
/// 200x50 grid full of styled text, marks and links is filled twice into one
/// buffer; none of its buffers may grow the second time.
#[test]
fn refilling_a_200x50_rich_snapshot_does_not_grow_any_buffer() {
    let mut e = emu(50, 200, 0);
    let mut bytes = Vec::new();
    for r in 0..50 {
        bytes.extend_from_slice(format!("\x1b[{};1H", r + 1).as_bytes());
        bytes.extend_from_slice(b"\x1b]8;id=k;http://example.test/\x07");
        for c in 0..198 {
            bytes.extend_from_slice(format!("\x1b[3{}m", c % 8).as_bytes());
            bytes.push(b'a' + (c % 26) as u8);
            if c % 7 == 0 {
                bytes.extend_from_slice("\u{301}".as_bytes());
            }
        }
        bytes.extend_from_slice(b"\x1b]8;;\x07\x1b[0m");
    }
    e.advance(&bytes);
    let mut s = RichSnapshot::default();
    assert!(e.rich_snapshot_into(&mut s));
    assert_eq!(s.cells.len(), 200 * 50);
    assert_eq!(s.link_count(), 1, "one OSC 8 id+URI is one table entry");
    assert!(!s.marks(0, 0).is_empty());
    let first = s.capacities();
    let ptr = s.cells.as_ptr();
    assert!(e.rich_snapshot_into(&mut s));
    assert_eq!(s.capacities(), first, "second fill grew a buffer");
    assert_eq!(s.cells.as_ptr(), ptr, "second fill reallocated the cells");
}

// ---- 2. hyperlinks ------------------------------------------------------

#[test]
fn osc8_hyperlinks_resolve_per_cell() {
    let mut e = emu(2, 30, 0);
    e.advance(
        b"\x1b]8;id=a;http://x.test/a\x07ab\x1b]8;;\x07 \x1b]8;;http://y.test/b;c\x07z\x1b]8;;\x07 \
          \x1b]8;id=a;http://x.test/a\x07q\x1b]8;;\x07",
    );
    let s = rich(&e);
    let a0 = s.get(0, 0).unwrap().link;
    assert!(!a0.is_none());
    assert_eq!(s.get(0, 1).unwrap().link, a0, "same link spans its cells");
    assert_eq!(s.link_uri(a0), Some("http://x.test/a"));
    assert_eq!(s.link_name(a0), Some("a"));
    assert!(s.get(0, 2).unwrap().link.is_none(), "closed by OSC 8 ;;");
    assert_eq!(s.link_at(0, 2), None);
    // A URI containing `;` is rebuilt whole.
    assert_eq!(s.link_at(0, 3), Some("http://y.test/b;c"));
    // The same id+URI later on the screen reuses the table entry.
    assert_eq!(s.get(0, 5).unwrap().link, a0);
    assert_eq!(s.link_count(), 2);
    assert_eq!(s.link_uri(LinkId::default()), None);
}

use crate::rich::LinkId;

// ---- 3. cursor ----------------------------------------------------------

#[test]
fn decscusr_selects_shape_and_blink() {
    let mut e = emu(4, 10, 0);
    let none = CursorStyle::default();
    assert_eq!(e.cursor_style(), none);
    for (seq, shape, blinking) in [
        (&b"\x1b[1 q"[..], CursorShape::Block, true),
        (b"\x1b[2 q", CursorShape::Block, false),
        (b"\x1b[3 q", CursorShape::Underline, true),
        (b"\x1b[4 q", CursorShape::Underline, false),
        (b"\x1b[5 q", CursorShape::Beam, true),
        (b"\x1b[6 q", CursorShape::Beam, false),
    ] {
        e.advance(seq);
        assert_eq!(e.cursor_style(), CursorStyle { shape, blinking }, "{seq:?}");
        assert_eq!(rich(&e).cursor_style, e.cursor_style());
    }
    // 0 restores the default.
    e.advance(b"\x1b[0 q");
    assert_eq!(e.cursor_style(), none);
    // DECSET 12 toggles blinking independently of the shape.
    e.advance(b"\x1b[6 q\x1b[?12h");
    assert!(e.cursor_style().blinking);
    assert_eq!(e.cursor_style().shape, CursorShape::Beam);
    // Visibility is a separate mode, carried in the snapshot too.
    e.advance(b"\x1b[?25l");
    assert!(!e.cursor_visible() && !rich(&e).cursor_visible);
}

// ---- 4. damage -----------------------------------------------------------

fn lines(d: &Damage) -> &[DamagedLine] {
    match d {
        Damage::Lines(l) => l,
        Damage::Full => panic!("expected partial damage, got Full"),
    }
}

#[test]
fn damage_is_full_then_sorted_dirty_ranges() {
    let mut e = emu(6, 20, 100);
    assert_eq!(
        e.take_damage(),
        Damage::Full,
        "a new terminal is fully dirty"
    );

    // Consumed by reading: the next call sees only the cursor cell.
    let idle = e.take_damage();
    assert_eq!(lines(&idle).len(), 1);

    e.advance(b"ab");
    let d = e.take_damage();
    let l = lines(&d);
    assert_eq!(l.len(), 1);
    assert_eq!((l[0].row, l[0].left), (0, 0));
    assert!(l[0].right >= 1 && l[0].right < 20);

    // Two distant rows (and the cursor's old cell) come back sorted by row.
    e.advance(b"\x1b[5;3Hx\x1b[2;7Hy");
    let d = e.take_damage();
    let rows: Vec<u16> = lines(&d).iter().map(|l| l.row).collect();
    assert!(
        rows.windows(2).all(|w| w[0] < w[1]),
        "sorted & unique: {rows:?}"
    );
    for want in [0, 1, 4] {
        assert!(rows.contains(&want), "{rows:?} missing {want}");
    }
    assert!(!rows.contains(&5));
    assert!(d.touches_row(4) && !d.touches_row(3));
    let l4 = lines(&d).iter().find(|l| l.row == 4).unwrap();
    assert_eq!(
        (l4.left, l4.right),
        (2, 3),
        "the written cell plus the cursor cell it left behind"
    );
}

#[test]
fn scrolling_resizing_and_screen_swaps_are_full_damage() {
    let mut e = emu(3, 10, 100);
    for i in 0..10 {
        e.advance(format!("l{i}\r\n").as_bytes());
    }
    e.take_damage();

    // Scrolling the display offset repaints every row.
    e.scroll_up(2);
    assert_eq!(e.take_damage(), Damage::Full);
    assert!(
        matches!(e.take_damage(), Damage::Lines(_)),
        "and is consumed"
    );

    // Output that scrolls the live screen is full damage too.
    e.scroll_reset();
    e.take_damage();
    e.advance(b"\r\nmore\r\n");
    assert_eq!(e.take_damage(), Damage::Full);

    e.resize(4, 12);
    assert_eq!(e.take_damage(), Damage::Full);

    e.take_damage();
    e.advance(b"\x1b[?1049h");
    assert_eq!(e.take_damage(), Damage::Full);
}

#[test]
fn selection_and_search_changes_report_full_damage() {
    let mut e = emu(4, 20, 0);
    e.advance(b"hello world");
    e.take_damage();
    e.take_damage();
    e.selection_start(SelectionKind::Simple, 0, 0, CellSide::Left);
    assert_eq!(
        e.take_damage(),
        Damage::Full,
        "grid damage cannot see highlights"
    );
    assert!(matches!(e.take_damage(), Damage::Lines(_)));
    e.selection_clear();
    assert_eq!(e.take_damage(), Damage::Full);
    e.search_set("world").unwrap();
    assert_eq!(e.take_damage(), Damage::Full);
}

#[test]
fn snapshot_and_damage_are_taken_together() {
    let mut e = emu(4, 20, 0);
    e.advance(b"first");
    let (mut s, mut d) = (RichSnapshot::default(), Damage::default());
    assert!(e.rich_snapshot_damage_into(&mut s, &mut d));
    assert_eq!(d, Damage::Full);
    assert_eq!(row_text(&s, 0), "first");
    e.advance(b"\x1b[3;1Hnext");
    assert!(e.rich_snapshot_damage_into(&mut s, &mut d));
    assert!(d.touches_row(2));
    assert_eq!(row_text(&s, 2), "next");
    // Consumed: the next call reports only what changed since (the cursor).
    assert!(e.rich_snapshot_damage_into(&mut s, &mut d));
    assert!(!d.touches_row(0) && !d.touches_row(1));
}

// ---- 5. scrollback -------------------------------------------------------

#[test]
fn history_len_display_offset_and_scroll_to_are_distinct_and_clamped() {
    let mut e = emu(3, 10, 100);
    assert_eq!(
        (e.history_len(), e.display_offset(), e.scrollback()),
        (0, 0, 0)
    );
    for i in 1..=10 {
        e.advance(format!("row{i}\r\n").as_bytes());
    }
    assert_eq!(
        e.history_len(),
        8,
        "10 rows printed + cursor row - 3 screen rows"
    );
    assert_eq!(e.display_offset(), 0);
    e.scroll_to(3);
    assert_eq!((e.display_offset(), e.scrollback()), (3, 3));
    assert_eq!(
        e.history_len(),
        8,
        "viewing history does not change its length"
    );
    e.scroll_to(1);
    assert_eq!(e.display_offset(), 1);
    e.scroll_to(9999);
    assert_eq!(e.display_offset(), 8, "clamped to history_len");
    e.scroll_to(0);
    assert_eq!(e.display_offset(), 0);

    // The alternate screen keeps no history.
    e.advance(b"\x1b[?1049h");
    assert_eq!(e.history_len(), 0);
    e.advance(b"\x1b[?1049l");
    assert_eq!(e.history_len(), 8);
}

#[test]
fn clear_history_keeps_the_screen() {
    let mut e = emu(3, 10, 100);
    for i in 1..=6 {
        e.advance(format!("r{i}\r\n").as_bytes());
    }
    let before = screen(&e);
    e.clear_history();
    assert_eq!(e.history_len(), 0);
    assert_eq!(screen(&e), before);
}

// ---- 6. apply_snapshot ---------------------------------------------------

#[test]
fn apply_snapshot_replaces_the_screen_and_keeps_history_without_duplicating() {
    let mut e = emu(3, 12, 100);
    for i in 1..=8 {
        e.advance(format!("old{i}\r\n").as_bytes());
    }
    let hist = e.history_len();
    assert_eq!(hist, 6);
    let history_before: Vec<String> = (0..hist as i32)
        .map(|i| row_of(&e, i - hist as i32))
        .collect();

    e.scroll_up(3);
    e.advance(b"\x1b[?25l\x1b[?1h");
    e.selection_start(SelectionKind::Simple, 0, 0, CellSide::Left);
    e.selection_update(0, 3, CellSide::Right);
    assert!(e.selection_range().is_some());

    e.apply_snapshot(
        3,
        12,
        b"\x1b[0m\x1b[2J\x1b[Hnew-one\x1b[2;1Hnew-two\x1b[3;3Hx\x1b[3;4H",
    );

    assert_eq!(screen(&e), ["new-one", "new-two", "  x"]);
    assert_eq!(
        e.history_len(),
        hist,
        "scrollback survived, nothing was pushed"
    );
    let history_after: Vec<String> = (0..hist as i32)
        .map(|i| row_of(&e, i - hist as i32))
        .collect();
    assert_eq!(history_after, history_before);
    assert!(
        !history_after.iter().any(|l| l.starts_with("new")),
        "the stale visible rows were discarded, not pushed to history"
    );
    assert_eq!(e.display_offset(), 0, "back on the live tail");
    assert!(e.selection_range().is_none(), "selection dropped");
    assert_eq!(e.cursor(), (2, 3));
    assert!(e.cursor_visible(), "the prelude restores DECTCEM");
    assert!(
        !e.application_cursor(),
        "and DECCKM, which the encoder only sets"
    );
    assert_eq!(e.take_damage(), Damage::Full);
}

/// Absolute-line text, via the legacy accessor.
fn row_of(e: &AlacrittyEmulator, line: i32) -> String {
    (0..e.size().1)
        .map(|c| e.cell_abs(line, c).map(|g| g.text).unwrap_or_default())
        .collect::<String>()
        .trim_end()
        .to_string()
}

#[test]
fn apply_snapshot_resizes_and_leaves_the_alternate_screen() {
    let mut e = emu(3, 10, 100);
    for i in 1..=5 {
        e.advance(format!("h{i}\r\n").as_bytes());
    }
    e.advance(b"\x1b[?1049hfullscreen");
    assert!(e.alt_screen());
    e.apply_snapshot(5, 16, b"\x1b[2J\x1b[Hprimary");
    assert_eq!(e.size(), (5, 16));
    assert!(!e.alt_screen());
    assert_eq!(screen(&e)[0], "primary");
    assert!(
        e.history_len() > 0,
        "the primary screen's scrollback is intact"
    );

    // A snapshot that is itself an alternate-screen picture enters it cleanly.
    e.apply_snapshot(5, 16, b"\x1b[?1049h\x1b[2J\x1b[Htui");
    assert!(e.alt_screen());
    assert_eq!(screen(&e)[0], "tui");
    // And a primary one afterwards returns to the preserved history.
    e.apply_snapshot(5, 16, b"\x1b[2J\x1b[Hback");
    assert!(!e.alt_screen());
    assert!(e.history_len() > 0);
}

#[test]
fn apply_snapshot_with_an_embedded_history_tail_appends_it() {
    let mut e = emu(3, 10, 100);
    for i in 1..=5 {
        e.advance(format!("keep{i}\r\n").as_bytes());
    }
    let before = e.history_len();
    // The daemon's resurrect recipe: tail text, CRLF, then the repaint.
    e.apply_snapshot(3, 10, b"t1\r\nt2\r\nt3\r\nt4\r\n\x1b[2J\x1b[Hscreen");
    assert_eq!(screen(&e)[0], "screen");
    assert!(
        e.history_len() >= before + 4,
        "the tail was appended after the kept history ({} -> {})",
        before,
        e.history_len()
    );
    // Callers wanting a replacement clear first.
    e.clear_history();
    e.apply_snapshot(3, 10, b"t1\r\nt2\r\n\x1b[2J\x1b[Hscreen");
    assert_eq!(e.history_len(), 2);
}

// ---- 7. selection --------------------------------------------------------

fn select_all(e: &mut AlacrittyEmulator, kind: SelectionKind, rows: i32, cols: u16) {
    e.selection_start(kind, 0, 0, CellSide::Left);
    e.selection_update(rows - 1, cols - 1, CellSide::Right);
}

#[test]
fn simple_selection_text_trims_trailing_blanks_and_joins_rows() {
    let mut e = emu(4, 10, 0);
    e.advance(b"foo   \r\nbar\r\n\r\nbaz");
    select_all(&mut e, SelectionKind::Simple, 4, 10);
    assert_eq!(e.selection_text().as_deref(), Some("foo\nbar\n\nbaz"));
    let r = e.selection_range().unwrap();
    assert_eq!(
        (r.start, r.end, r.block),
        (AbsPoint::new(0, 0), AbsPoint::new(3, 9), false)
    );
    assert!(r.contains(AbsPoint::new(1, 5)));

    // A partial, mid-row drag: the sides decide which edge cells count.
    e.selection_start(SelectionKind::Simple, 0, 1, CellSide::Left);
    e.selection_update(1, 1, CellSide::Right);
    assert_eq!(e.selection_text().as_deref(), Some("oo\nba"));
    e.selection_clear();
    assert!(e.selection_range().is_none() && e.selection_text().is_none());
}

#[test]
fn soft_wrapped_rows_are_joined_without_a_newline() {
    let mut e = emu(4, 10, 0);
    // 25 chars wrap over three rows; a hard newline follows.
    e.advance(b"abcdefghijklmnopqrstuvwxy\r\nnext");
    select_all(&mut e, SelectionKind::Simple, 4, 10);
    assert_eq!(
        e.selection_text().as_deref(),
        Some("abcdefghijklmnopqrstuvwxy\nnext")
    );
    // A selection ending mid-wrap still carries no newline.
    e.selection_start(SelectionKind::Simple, 0, 8, CellSide::Left);
    e.selection_update(1, 1, CellSide::Right);
    assert_eq!(e.selection_text().as_deref(), Some("ijkl"));
}

#[test]
fn wide_glyphs_and_combining_marks_are_selected_whole() {
    let mut e = emu(2, 10, 0);
    e.advance("a漢e\u{301}z".as_bytes());
    select_all(&mut e, SelectionKind::Simple, 1, 10);
    assert_eq!(e.selection_text().as_deref(), Some("a漢e\u{301}z"));
}

#[test]
fn semantic_selection_grows_to_word_boundaries() {
    let mut e = emu(2, 30, 0);
    e.advance(b"say hello_world, bye");
    e.selection_start(SelectionKind::Semantic, 0, 6, CellSide::Left);
    assert_eq!(e.selection_text().as_deref(), Some("hello_world"));
    let r = e.selection_range().unwrap();
    assert_eq!((r.start.col, r.end.col), (4, 14));
    // Dragging extends by whole words.
    e.selection_update(0, 18, CellSide::Right);
    assert_eq!(e.selection_text().as_deref(), Some("hello_world, bye"));
}

#[test]
fn line_selection_takes_whole_logical_lines() {
    let mut e = emu(4, 10, 0);
    e.advance(b"one\r\nabcdefghijklmno\r\nthree");
    // Row 2 is the soft-wrapped continuation of row 1's logical line.
    e.selection_start(SelectionKind::Lines, 2, 3, CellSide::Left);
    assert_eq!(e.selection_text().as_deref(), Some("abcdefghijklmno\n"));
    let r = e.selection_range().unwrap();
    assert_eq!((r.start.line, r.end.line), (1, 2));
}

#[test]
fn block_selection_is_a_rectangle() {
    let mut e = emu(3, 10, 0);
    e.advance(b"abcdef\r\nghijkl\r\nmnopqr");
    e.selection_start(SelectionKind::Block, 0, 1, CellSide::Left);
    e.selection_update(2, 3, CellSide::Right);
    assert_eq!(e.selection_text().as_deref(), Some("bcd\nhij\nnop"));
    let r = e.selection_range().unwrap();
    assert!(r.block);
    assert_eq!(r.cols_on_line(1, 10), Some(1..=3));
    assert!(!r.contains(AbsPoint::new(1, 4)));
}

#[test]
fn selection_anchors_stick_to_text_while_the_view_scrolls() {
    let mut e = emu(3, 10, 100);
    for i in 1..=6 {
        e.advance(format!("row{i}\r\n").as_bytes());
    }
    // Viewport row 0 now shows "row5"; select it, then scroll back.
    e.selection_start(SelectionKind::Semantic, 0, 1, CellSide::Left);
    assert_eq!(e.selection_text().as_deref(), Some("row5"));
    let before = e.selection_range().unwrap();
    e.scroll_up(2);
    assert_eq!(
        e.selection_range(),
        Some(before),
        "absolute coordinates do not move"
    );
    assert_eq!(e.selection_text().as_deref(), Some("row5"));
    assert_eq!(before.start.viewport_row(e.display_offset(), 3), Some(2));
    // Starting a selection while scrolled uses the displayed row.
    e.selection_start(SelectionKind::Semantic, 0, 1, CellSide::Left);
    assert_eq!(e.selection_text().as_deref(), Some("row3"));
}

#[test]
fn erasing_the_selected_text_drops_the_selection() {
    let mut e = emu(3, 10, 0);
    e.advance(b"secret");
    e.selection_start(SelectionKind::Semantic, 0, 1, CellSide::Left);
    assert!(e.selection_range().is_some());
    e.advance(b"\x1b[2J");
    assert!(e.selection_range().is_none());
}

#[test]
fn selection_clamps_out_of_range_coordinates() {
    let mut e = emu(2, 5, 0);
    e.advance(b"abcde\r\nfghij");
    e.selection_start(SelectionKind::Simple, 0, 0, CellSide::Left);
    // A drag pointer below the view and far right of it.
    e.selection_update(40, 500, CellSide::Right);
    assert_eq!(e.selection_text().as_deref(), Some("abcde\nfghij"));
}

// ---- 8. search -----------------------------------------------------------

#[test]
fn search_finds_matches_in_screen_and_scrollback() {
    let mut e = emu(3, 20, 100);
    for i in 1..=8 {
        e.advance(format!("item{i} needle{i}\r\n").as_bytes());
    }
    e.advance(b"tail NEEDLE");
    // Scrollback is searched, oldest first.
    let all = {
        e.search_set("needle").unwrap();
        e.search_all(100)
    };
    assert_eq!(
        all.len(),
        9,
        "smart-case: lowercase pattern matches NEEDLE too"
    );
    assert!(all.windows(2).all(|w| w[0].start < w[1].start));
    assert_eq!(all[0].start.line, -(e.history_len() as i32));
    assert_eq!((all[0].start.col, all[0].end.col), (6, 11));
    assert_eq!(e.search_all(2).len(), 2, "max bounds the result");

    // Forward from the top: the first at-or-after match, then the next.
    let from = AbsPoint::new(-(e.history_len() as i32), 0);
    let m1 = e
        .search("needle", SearchDirection::Forward, from)
        .unwrap()
        .unwrap();
    assert_eq!(m1, all[0]);
    let m2 = e
        .search_next(
            SearchDirection::Forward,
            AbsPoint::new(m1.start.line, m1.start.col + 1),
        )
        .unwrap();
    assert_eq!(m2, all[1]);
    // Backward from the live tail lands on the last match.
    let last = e
        .search_next(SearchDirection::Backward, AbsPoint::new(2, 19))
        .unwrap();
    assert_eq!(last, *all.last().unwrap());
    // Wraps around the whole buffer.
    let wrapped = e
        .search_next(SearchDirection::Forward, AbsPoint::new(2, 19))
        .unwrap();
    assert_eq!(wrapped, all[0]);
}

#[test]
fn search_is_smart_case_and_reports_bad_patterns() {
    let mut e = emu(2, 20, 0);
    e.advance(b"Foo foo FOO");
    e.search_set("foo").unwrap();
    assert_eq!(e.search_all(10).len(), 3);
    e.search_set("Foo").unwrap();
    assert_eq!(
        e.search_all(10).len(),
        1,
        "an uppercase letter makes it case-sensitive"
    );
    let err = e.search_set("(unclosed").unwrap_err();
    assert!(err.to_string().contains("invalid search pattern"));
    // A failed compile leaves the previous search active.
    assert_eq!(e.search_all(10).len(), 1);
    e.search_clear();
    assert!(e.search_all(10).is_empty());
    assert_eq!(
        e.search_next(SearchDirection::Forward, AbsPoint::new(0, 0)),
        None
    );
    assert_eq!(
        e.search("zzz", SearchDirection::Forward, AbsPoint::new(0, 0)),
        Ok(None)
    );
}

#[test]
fn matches_in_viewport_follow_the_scroll_and_wrapped_rows() {
    let mut e = emu(3, 10, 100);
    e.advance(b"find me\r\n");
    for i in 0..6 {
        e.advance(format!("pad{i}\r\n").as_bytes());
    }
    e.advance(b"xx find me");
    e.search_set("find me").unwrap();
    // The live view shows only the last one.
    let live = e.matches_in_viewport();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].start.col, 3);
    assert_eq!(live[0].start.viewport_row(0, 3), Some(2));
    // Scrolled to the top of history, only the first.
    e.scroll_to(e.history_len());
    let top = e.matches_in_viewport();
    assert_eq!(top.len(), 1);
    assert_eq!(top[0].start, AbsPoint::new(-(e.history_len() as i32), 0));
    assert_eq!(top[0].start.viewport_row(e.display_offset(), 3), Some(0));
    // No active search, no matches.
    e.search_clear();
    assert!(e.matches_in_viewport().is_empty());

    // A match that soft-wraps across rows is one match with a per-row extent.
    let mut e = emu(3, 6, 0);
    e.advance(b"abcdneedleXYZ");
    e.search_set("needle").unwrap();
    let m = e.matches_in_viewport();
    assert_eq!(m.len(), 1);
    assert_eq!(
        (m[0].start, m[0].end),
        (AbsPoint::new(0, 4), AbsPoint::new(1, 3))
    );
    assert_eq!(m[0].cols_on_line(0, 6), Some(4..=5));
    assert_eq!(m[0].cols_on_line(1, 6), Some(0..=3));
    assert_eq!(m[0].cols_on_line(2, 6), None);
}

// ---- 9. modes, sync, events ---------------------------------------------

#[test]
fn focus_alternate_scroll_modes_follow_decset() {
    let mut e = emu(2, 10, 0);
    assert!(!e.focus_reporting());
    e.advance(b"\x1b[?1004h");
    assert!(e.focus_reporting());
    e.advance(b"\x1b[?1004l");
    assert!(!e.focus_reporting());
    // alacritty enables alternate scroll by default; DECSET 1007 toggles it.
    assert!(e.alternate_scroll());
    e.advance(b"\x1b[?1007l");
    assert!(!e.alternate_scroll());
    e.advance(b"\x1b[?1007h");
    assert!(e.alternate_scroll());
    let m = crate::input::TermModes::from_emulator(&e, false);
    assert!(m.alternate_scroll && !m.focus_reporting);
    e.advance(b"\x1b[?1004h");
    let m = crate::input::TermModes::from_emulator(&e, false);
    assert_eq!(
        crate::input::encode_focus(true, &m).as_deref(),
        Some(&b"\x1b[I"[..])
    );
}

#[test]
fn synchronized_update_holds_output_until_the_end_marker() {
    let mut e = emu(2, 20, 0);
    assert!(!e.synchronized_update() && e.sync_deadline().is_none());
    e.advance(b"before\x1b[?2026hHELD");
    assert!(e.synchronized_update());
    assert!(e.sync_deadline().is_some());
    assert_eq!(
        screen(&e)[0],
        "before",
        "output is held back, the old frame stays"
    );
    e.advance(b" more\x1b[?2026l");
    assert!(!e.synchronized_update() && e.sync_deadline().is_none());
    assert_eq!(screen(&e)[0], "beforeHELD more");
}

#[test]
fn an_unterminated_synchronized_update_expires() {
    let mut e = emu(2, 20, 0);
    e.advance(b"\x1b[?2026hstuck");
    assert!(!e.poll_sync_timeout(), "not expired yet");
    assert_eq!(screen(&e)[0], "");
    let deadline = e.sync_deadline().unwrap();
    while web_time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(e.poll_sync_timeout());
    assert_eq!(screen(&e)[0], "stuck");
    assert!(!e.synchronized_update());
    assert!(!e.poll_sync_timeout(), "nothing left to expire");
}

#[test]
fn a_feeder_ends_an_expired_synchronized_update_on_its_next_chunk() {
    let e = emu(2, 20, 0);
    let mut f = e.feeder().unwrap();
    f.advance(b"\x1b[?2026hlate");
    assert!(
        e.synchronized_update(),
        "the feeder's parser state is visible"
    );
    assert_eq!(screen(&e)[0], "");
    let deadline = e.sync_deadline().unwrap();
    while web_time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    f.advance(b"!");
    assert_eq!(screen(&e)[0], "late!");
    assert!(!e.synchronized_update());
}

#[test]
fn events_queue_title_icon_bell_notification_and_clipboard() {
    let mut e = emu(2, 20, 0);
    assert!(e.take_events().is_empty());
    e.advance(b"\x1b]2;build\x07\x07\x1b]1;icon\x07\x1b]9;done\x07");
    e.advance(b"\x1b]777;notify;CI;green\x1b\\\x1b]52;c;aGVsbG8=\x07\x1b]2;\x07");
    let evs = e.take_events();
    assert_eq!(
        evs,
        vec![
            TermEvent::Title(Some("build".into())),
            TermEvent::Bell,
            TermEvent::IconName("icon".into()),
            TermEvent::Notification {
                title: None,
                body: "done".into()
            },
            TermEvent::Notification {
                title: Some("CI".into()),
                body: "green".into()
            },
            TermEvent::ClipboardStore {
                kind: ClipboardKind::Clipboard,
                text: "hello".into()
            },
            TermEvent::Title(Some(String::new())),
        ]
    );
    assert!(e.take_events().is_empty(), "draining empties the queue");
    // The existing title accessor is untouched by the queue.
    e.advance(b"\x1b]2;kept\x07");
    assert_eq!(e.title().as_deref(), Some("kept"));
    e.take_events();
    e.advance(b"\x1b]2;kept\x07");
    assert_eq!(e.title().as_deref(), Some("kept"));
}

#[test]
fn events_from_a_feeder_reach_the_same_queue() {
    let mut e = emu(2, 20, 0);
    let mut f = e.feeder().unwrap();
    f.advance(b"\x07\x1b]9;from feeder\x07");
    assert_eq!(
        e.take_events(),
        vec![
            TermEvent::Bell,
            TermEvent::Notification {
                title: None,
                body: "from feeder".into()
            }
        ]
    );
}

#[test]
fn an_undrained_queue_stays_bounded() {
    let mut e = emu(2, 20, 0);
    for _ in 0..crate::events::EVENT_QUEUE_CAP * 3 {
        e.advance(b"\x07");
    }
    assert_eq!(e.take_events().len(), crate::events::EVENT_QUEUE_CAP);
}

#[test]
fn trait_defaults_keep_minimal_emulators_compiling() {
    /// What the host's `InertPaneEmulator` looks like: only the required
    /// methods.
    struct Minimal;
    impl PaneEmulator for Minimal {
        fn advance(&mut self, _: &[u8]) {}
        fn resize(&mut self, _: u16, _: u16) {}
        fn size(&self) -> (u16, u16) {
            (1, 1)
        }
        fn cell(&self, _: u16, _: u16) -> Option<GridCell> {
            None
        }
        fn cursor(&self) -> (u16, u16) {
            (0, 0)
        }
    }
    let mut m = Minimal;
    let mut s = RichSnapshot::default();
    assert!(!m.rich_snapshot_into(&mut s));
    assert_eq!(m.take_damage(), Damage::Full);
    assert_eq!(m.history_len(), 0);
    assert_eq!(m.display_offset(), 0);
    assert_eq!(m.cursor_style(), CursorStyle::default());
    assert!(m.search_set("x").is_err());
    assert!(m.take_events().is_empty());
    assert_eq!(m.kitty_flags(), KittyFlags::NONE);
    assert!(m.selection_text().is_none() && m.selection_range().is_none());
}

#[test]
fn row_wrap_reports_soft_wraps_and_the_wide_glyph_pad() {
    let mut e = emu(4, 5, 10);
    e.advance("abcdefg\r\nabcd界".as_bytes());
    assert_eq!(e.row_wrap(0), Some(5));
    assert_eq!(e.row_wrap(1), None, "hard line end");
    assert_eq!(e.row_wrap(2), Some(4), "the padded column is not text");
    assert_eq!((e.row_wrap(-1), e.row_wrap(4)), (None, None));
    // Rows keep the flag in history.
    e.advance(b"\r\nx\r\ny");
    assert_eq!(e.row_wrap(-2), Some(5));
    let (_, wraps, offset) = e.grid_snapshot_with_offset().unwrap();
    assert_eq!((wraps, offset), (vec![Some(4), None, None, None], 0));
}

#[test]
fn a_relative_replacement_counts_from_where_the_selection_moved() {
    let mut e = emu(3, 20, 10);
    assert_eq!(
        e.selection_replace_relative(AbsPoint::new(0, 0), AbsPoint::new(0, 1)),
        None,
        "nothing to count from"
    );
    e.advance(b"alpha\r\nbeta\r\ngamma");
    e.selection_start(SelectionKind::Simple, 1, 0, CellSide::Left);
    e.selection_update(1, 0, CellSide::Right);
    e.advance(b"\r\ndelta\r\nomega");
    let range = e
        .selection_replace_relative(AbsPoint::new(-1, 2), AbsPoint::new(0, 3))
        .unwrap();
    assert_eq!(
        (range.start, range.end),
        (AbsPoint::new(-2, 2), AbsPoint::new(-1, 3))
    );
    assert_eq!(e.selection_text().as_deref(), Some("pha\nbeta"));
}
