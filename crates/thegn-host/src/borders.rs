//! Pane frame rendering: every center pane is a rounded-corner "card" on the
//! darker center background — chrome zones are tinted, terminals are windows.
//! The pane's title (program · worktree) is embedded in the top border; the
//! focused pane's ring renders in the configurable focus color (`[theme]
//! focus_border`, light blue by default). Frames live in the 1-cell ring
//! [`crate::center::CenterTree::layout_framed`] reserves, so the layout never
//! shifts when focus moves.

use termwiz::cell::AttributeChange;
use termwiz::color::ColorAttribute;
use termwiz::surface::{Change, Position, Surface};
use unicode_width::UnicodeWidthStr;

use crate::center::PaneId;
use crate::compositor::Rect;

/// Draw a box ring. Corner/edge glyphs come from the active terminal glyph set
/// ([`crate::caps::active_glyphs`]): rounded Unicode (`╭╮╰╯─│`) on capable
/// terminals, ASCII (`+ - |`) when degraded.
fn draw_box_chars(surface: &mut Surface, rect: Rect, fg: ColorAttribute, bg: ColorAttribute) {
    if rect.cols < 2 || rect.rows < 2 {
        return;
    }
    let g = crate::caps::active_glyphs();
    let right = rect.x + rect.cols - 1;
    let bottom = rect.y + rect.rows - 1;
    let horiz = g.box_h.repeat(rect.cols.saturating_sub(2));

    let mut put = |x: usize, y: usize, text: &str| {
        surface.add_change(Change::CursorPosition {
            x: Position::Absolute(x),
            y: Position::Absolute(y),
        });
        surface.add_change(Change::Attribute(AttributeChange::Foreground(fg)));
        surface.add_change(Change::Attribute(AttributeChange::Background(bg)));
        surface.add_change(Change::Text(text.to_string()));
    };

    put(rect.x, rect.y, &format!("{}{horiz}{}", g.box_tl, g.box_tr));
    put(rect.x, bottom, &format!("{}{horiz}{}", g.box_bl, g.box_br));
    for y in (rect.y + 1)..bottom {
        put(rect.x, y, g.box_v);
        put(right, y, g.box_v);
    }
}

/// Colors for one card: ring, embedded title, and the bg behind both.
pub struct CardStyle {
    pub border: ColorAttribute,
    pub title: ColorAttribute,
    pub bg: ColorAttribute,
}

/// A rounded-corner card with `title` embedded in the top border:
/// `╭─ zsh · feat ──────╮`. The title is skipped (ring only) when it is empty
/// or the card is too narrow to keep at least a few dashes around it.
pub fn draw_card(surface: &mut Surface, rect: Rect, title: &str, style: &CardStyle) {
    draw_box_chars(surface, rect, style.border, style.bg);
    if rect.rows < 2 {
        return;
    }
    draw_border_title(surface, rect, title, style);
}

/// The title as it fits a border `cols` wide — `╭─ title ─…`: corner + 1 dash +
/// padded title, and ≥ 3 trailing cells; ellipsized when too long. `None` when
/// the title is empty or the border too narrow to keep a few dashes around it.
fn fitted_title(title: &str, cols: usize) -> Option<String> {
    if title.is_empty() || cols < 10 {
        return None;
    }
    let avail = cols - 6;
    if avail < 4 {
        return None;
    }
    Some(if UnicodeWidthStr::width(title) > avail {
        let mut t: String = crate::seg::take_cols(title, avail - 1).to_string();
        t.push('…');
        t
    } else {
        title.to_string()
    })
}

/// Embed `title` in the top border row of `rect` (see [`fitted_title`]).
fn draw_border_title(surface: &mut Surface, rect: Rect, title: &str, style: &CardStyle) {
    if let Some((name, status)) = provider_trust_suffix(title) {
        draw_border_title_with_trust(surface, rect, name, status, style);
        return;
    }
    let Some(shown) = fitted_title(title, rect.cols) else {
        return;
    };
    surface.add_change(Change::CursorPosition {
        x: Position::Absolute(rect.x + 2),
        y: Position::Absolute(rect.y),
    });
    surface.add_change(Change::Attribute(AttributeChange::Foreground(style.title)));
    surface.add_change(Change::Attribute(AttributeChange::Background(style.bg)));
    surface.add_change(Change::Text(format!(" {shown} ")));
}

fn provider_trust_suffix(title: &str) -> Option<(&str, &str)> {
    let (name, suffix) = title.rsplit_once(" · provider-managed (")?;
    let status = suffix.strip_suffix(')')?;
    matches!(status, "verified" | "unverified").then_some((name, status))
}

/// Give the host-owned trust state the first border cells, then fit the
/// app-supplied title into what remains. At narrow widths the badge contracts
/// to `verified` or `unverified`, keeping the state visible when possible.
fn draw_border_title_with_trust(
    surface: &mut Surface,
    rect: Rect,
    name: &str,
    status: &str,
    style: &CardStyle,
) {
    if rect.cols < 10 {
        return;
    }
    let available = rect.cols - 6;
    let full_badge = format!("provider-managed ({status})");
    let badge = if available >= UnicodeWidthStr::width(full_badge.as_str()) + 3 {
        full_badge
    } else {
        status.to_string()
    };
    let badge_width = UnicodeWidthStr::width(badge.as_str());
    if available < badge_width {
        return;
    }
    let name_width = available.saturating_sub(badge_width + 3);
    let shown_name = if name_width == 0 || name.is_empty() {
        String::new()
    } else if UnicodeWidthStr::width(name) > name_width {
        let mut clipped = crate::seg::take_cols(name, name_width.saturating_sub(1)).to_string();
        if name_width > 1 {
            clipped.push('…');
        }
        clipped
    } else {
        name.to_string()
    };
    surface.add_change(Change::CursorPosition {
        x: Position::Absolute(rect.x + 2),
        y: Position::Absolute(rect.y),
    });
    surface.add_change(Change::Attribute(AttributeChange::Foreground(style.border)));
    surface.add_change(Change::Attribute(AttributeChange::Background(style.bg)));
    surface.add_change(Change::Text(format!(" {badge} ")));
    if !shown_name.is_empty() {
        surface.add_change(Change::Attribute(AttributeChange::Foreground(style.title)));
        surface.add_change(Change::Text(format!("· {shown_name} ")));
    }
}

/// Paint the collapsed members of a stacked (zoomed) tab: each is a one-row
/// title bar `╭─ nvim · feat ─────╮` — the top edge of a card whose body is
/// folded away, zellij-style — in the unfocused ring colour. `bars` comes from
/// [`crate::center::CenterTree::stack_bars`]; glyphs degrade with the active
/// set like every other ring.
pub fn draw_stack_bars(
    surface: &mut Surface,
    bars: &[(PaneId, Rect)],
    style: &FrameStyle,
    title_of: &dyn Fn(PaneId) -> String,
) {
    let g = crate::caps::active_glyphs();
    let card = CardStyle {
        border: style.border,
        title: style.title,
        bg: style.bg,
    };
    for (id, rect) in bars {
        if rect.cols < 2 || rect.rows == 0 {
            continue;
        }
        surface.add_change(Change::CursorPosition {
            x: Position::Absolute(rect.x),
            y: Position::Absolute(rect.y),
        });
        surface.add_change(Change::Attribute(AttributeChange::Foreground(card.border)));
        surface.add_change(Change::Attribute(AttributeChange::Background(card.bg)));
        surface.add_change(Change::Text(format!(
            "{}{}{}",
            g.box_tl,
            g.box_h.repeat(rect.cols - 2),
            g.box_tr
        )));
        draw_border_title(surface, *rect, &title_of(*id), &card);
    }
}

/// Colors for the pane-frame pass.
pub struct FrameStyle {
    pub border: ColorAttribute,
    pub focus: ColorAttribute,
    pub bg: ColorAttribute,
    pub title: ColorAttribute,
    pub title_focused: ColorAttribute,
}

/// Paint every pane's card: unfocused panes in `border`, then the focused pane
/// last in `focus` (so it always reads on top). `focused` is only honored when
/// the center zone owns focus — otherwise every ring is dim, which is how you
/// see that the sidebar/panel has the keyboard. `title_of` supplies the text
/// embedded in each card's top border (empty → plain ring).
pub fn draw_pane_frames(
    surface: &mut Surface,
    frames: &[(PaneId, Rect, Rect)],
    focused: Option<PaneId>,
    style: &FrameStyle,
    title_of: &dyn Fn(PaneId) -> String,
) {
    for (id, frame, _) in frames {
        if Some(*id) != focused {
            draw_card(
                surface,
                *frame,
                &title_of(*id),
                &CardStyle {
                    border: style.border,
                    title: style.title,
                    bg: style.bg,
                },
            );
        }
    }
    if let Some(f) = focused
        && let Some((_, frame, _)) = frames.iter().find(|(id, _, _)| *id == f)
    {
        draw_card(
            surface,
            *frame,
            &title_of(f),
            &CardStyle {
                border: style.focus,
                title: style.title_focused,
                bg: style.bg,
            },
        );
    }
}

/// How a drag-rearrange drop target is highlighted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropHighlight {
    /// A swap: the whole target ring lights up.
    Swap,
    /// A re-anchor on a side: that edge of the target lights up.
    Side(crate::center::Side),
}

/// Overlay a drag-drop target highlight on `frame` in `color` (a theme role the
/// caller resolves — no literal here), painted last so it reads on top of the
/// pane card. Glyphs come from the active set, so it degrades with everything
/// else.
pub fn draw_drop_highlight(
    surface: &mut Surface,
    frame: Rect,
    kind: DropHighlight,
    color: ColorAttribute,
    bg: ColorAttribute,
) {
    match kind {
        DropHighlight::Swap => draw_box_chars(surface, frame, color, bg),
        DropHighlight::Side(side) => draw_edge(surface, frame, side, color, bg),
    }
}

/// Paint one edge of `rect` in `fg` (the re-anchor affordance).
fn draw_edge(
    surface: &mut Surface,
    rect: Rect,
    side: crate::center::Side,
    fg: ColorAttribute,
    bg: ColorAttribute,
) {
    use crate::center::Side;
    if rect.cols < 2 || rect.rows < 2 {
        return;
    }
    let g = crate::caps::active_glyphs();
    let right = rect.x + rect.cols - 1;
    let bottom = rect.y + rect.rows - 1;
    let mut put = |x: usize, y: usize, text: &str| {
        surface.add_change(Change::CursorPosition {
            x: Position::Absolute(x),
            y: Position::Absolute(y),
        });
        surface.add_change(Change::Attribute(AttributeChange::Foreground(fg)));
        surface.add_change(Change::Attribute(AttributeChange::Background(bg)));
        surface.add_change(Change::Text(text.to_string()));
    };
    match side {
        Side::Left => {
            for y in rect.y..=bottom {
                put(rect.x, y, g.box_v);
            }
        }
        Side::Right => {
            for y in rect.y..=bottom {
                put(right, y, g.box_v);
            }
        }
        Side::Top => put(rect.x, rect.y, &g.box_h.repeat(rect.cols)),
        Side::Bottom => put(rect.x, bottom, &g.box_h.repeat(rect.cols)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::center::CenterTree;

    fn cell_text(s: &mut Surface, x: usize, y: usize) -> String {
        s.screen_cells()[y][x].str().to_string()
    }

    fn row_text(s: &mut Surface, y: usize) -> String {
        s.screen_cells()[y].iter().map(|c| c.str()).collect()
    }

    fn style() -> FrameStyle {
        FrameStyle {
            border: ColorAttribute::Default,
            focus: ColorAttribute::Default,
            bg: ColorAttribute::Default,
            title: ColorAttribute::Default,
            title_focused: ColorAttribute::Default,
        }
    }

    #[test]
    fn card_degrades_to_ascii_box() {
        use thegn_core::termcaps::UnicodeLevel;
        crate::caps::test_override::with_unicode(UnicodeLevel::Ascii, || {
            let mut s = Surface::new(20, 4);
            let r = Rect {
                x: 0,
                y: 0,
                cols: 20,
                rows: 4,
            };
            draw_card(
                &mut s,
                r,
                "zsh",
                &CardStyle {
                    border: ColorAttribute::Default,
                    title: ColorAttribute::Default,
                    bg: ColorAttribute::Default,
                },
            );
            assert_eq!(cell_text(&mut s, 0, 0), "+");
            assert_eq!(cell_text(&mut s, 19, 0), "+");
            assert_eq!(cell_text(&mut s, 0, 3), "+");
            assert_eq!(cell_text(&mut s, 19, 3), "+");
            assert_eq!(cell_text(&mut s, 0, 2), "|");
            assert_eq!(cell_text(&mut s, 19, 2), "|");
            assert_eq!(cell_text(&mut s, 1, 0), "-"); // dash before the title
            assert_eq!(cell_text(&mut s, 17, 0), "-"); // trailing dash
            // No Unicode box glyph anywhere on the top row.
            let top = row_text(&mut s, 0);
            assert!(
                !top.contains('╭') && !top.contains('─'),
                "ascii only: {top:?}"
            );
        });
    }

    #[test]
    fn card_has_rounded_corners_and_embedded_title() {
        let mut s = Surface::new(20, 4);
        let r = Rect {
            x: 0,
            y: 0,
            cols: 20,
            rows: 4,
        };
        draw_card(
            &mut s,
            r,
            "zsh · feat",
            &CardStyle {
                border: ColorAttribute::Default,
                title: ColorAttribute::Default,
                bg: ColorAttribute::Default,
            },
        );
        assert_eq!(cell_text(&mut s, 0, 0), "╭");
        assert_eq!(cell_text(&mut s, 19, 0), "╮");
        assert_eq!(cell_text(&mut s, 0, 3), "╰");
        assert_eq!(cell_text(&mut s, 19, 3), "╯");
        assert_eq!(row_text(&mut s, 0), "╭─ zsh · feat ─────╮");
        // Edges + interior.
        assert_eq!(cell_text(&mut s, 0, 2), "│");
        assert_eq!(cell_text(&mut s, 19, 2), "│");
        assert_eq!(cell_text(&mut s, 5, 2), " ");
    }

    #[test]
    fn card_truncates_long_titles_with_ellipsis() {
        let mut s = Surface::new(14, 3);
        let r = Rect {
            x: 0,
            y: 0,
            cols: 14,
            rows: 3,
        };
        draw_card(
            &mut s,
            r,
            "averylongprogramname",
            &CardStyle {
                border: ColorAttribute::Default,
                title: ColorAttribute::Default,
                bg: ColorAttribute::Default,
            },
        );
        // avail = 14 - 6 = 8 → 7 chars + ellipsis.
        assert_eq!(row_text(&mut s, 0), "╭─ averylo… ─╮");
    }

    #[test]
    fn card_skips_title_when_too_narrow_or_empty() {
        for title in ["zsh", ""] {
            let mut s = Surface::new(8, 3);
            let r = Rect {
                x: 0,
                y: 0,
                cols: 8,
                rows: 3,
            };
            draw_card(
                &mut s,
                r,
                title,
                &CardStyle {
                    border: ColorAttribute::Default,
                    title: ColorAttribute::Default,
                    bg: ColorAttribute::Default,
                },
            );
            assert_eq!(row_text(&mut s, 0), "╭──────╮", "title {title:?}");
        }
    }

    #[test]
    fn degenerate_rects_draw_nothing() {
        let mut s = Surface::new(4, 4);
        for (cols, rows) in [(0, 0), (1, 3), (3, 1)] {
            let r = Rect {
                x: 0,
                y: 0,
                cols,
                rows,
            };
            draw_card(
                &mut s,
                r,
                "t",
                &CardStyle {
                    border: ColorAttribute::Default,
                    title: ColorAttribute::Default,
                    bg: ColorAttribute::Default,
                },
            );
        }
        assert_eq!(cell_text(&mut s, 0, 0), " ");
    }

    #[test]
    fn framed_layout_reserves_the_ring_and_frames_render() {
        let tree = CenterTree::single(7);
        let area = Rect {
            x: 2,
            y: 1,
            cols: 20,
            rows: 10,
        };
        let frames = tree.layout_framed(area);
        assert_eq!(frames.len(), 1);
        let (id, frame, content) = frames[0];
        assert_eq!(id, 7);
        assert_eq!(frame, area);
        // Frame ring (1) each side; default pane padding is 0 (flush).
        assert_eq!(
            content,
            Rect {
                x: 3,
                y: 2,
                cols: 18,
                rows: 8
            }
        );

        let mut s = Surface::new(30, 12);
        draw_pane_frames(&mut s, &frames, Some(7), &style(), &|_| String::new());
        assert_eq!(cell_text(&mut s, 2, 1), "╭");
        assert_eq!(cell_text(&mut s, 21, 10), "╯");
    }

    #[test]
    fn stack_bars_render_as_one_row_titled_edges() {
        let tree = CenterTree::Stack {
            panes: vec![1, 2, 3],
            active: 1,
        };
        let area = Rect {
            x: 0,
            y: 0,
            cols: 20,
            rows: 10,
        };
        let mut s = Surface::new(20, 10);
        draw_stack_bars(&mut s, &tree.stack_bars(area), &style(), &|id| {
            format!("p{id}")
        });
        // Pane 1 collapses above, pane 3 below; each is a single titled edge.
        assert_eq!(row_text(&mut s, 0), "╭─ p1 ─────────────╮");
        assert_eq!(row_text(&mut s, 9), "╭─ p3 ─────────────╮");
        // The expanded pane's rows are untouched by the bar pass.
        assert_eq!(row_text(&mut s, 1).trim(), "");
    }

    #[test]
    fn stack_bars_degrade_to_ascii_and_truncate() {
        use thegn_core::termcaps::UnicodeLevel;
        crate::caps::test_override::with_unicode(UnicodeLevel::Ascii, || {
            let bar = Rect {
                x: 0,
                y: 0,
                cols: 14,
                rows: 1,
            };
            let mut s = Surface::new(14, 1);
            draw_stack_bars(&mut s, &[(1, bar)], &style(), &|_| {
                "averylongprogramname".into()
            });
            assert_eq!(row_text(&mut s, 0), "+- averylo… -+");
        });
    }

    #[test]
    fn focused_pane_card_carries_the_title() {
        let tree = CenterTree::single(3);
        let area = Rect {
            x: 0,
            y: 0,
            cols: 24,
            rows: 6,
        };
        let frames = tree.layout_framed(area);
        let mut s = Surface::new(24, 6);
        draw_pane_frames(&mut s, &frames, Some(3), &style(), &|id| {
            format!("pane-{id}")
        });
        assert!(row_text(&mut s, 0).contains(" pane-3 "));
    }

    #[test]
    fn provider_trust_stays_visible_ahead_of_long_shell_and_agent_titles() {
        let style = CardStyle {
            border: ColorAttribute::Default,
            title: ColorAttribute::Default,
            bg: ColorAttribute::Default,
        };
        for program in ["sh", "claude"] {
            for (state, expected) in [
                ("unverified", "provider-managed (unverified)"),
                ("verified", "provider-managed (verified)"),
            ] {
                let title = format!(
                    "{program}-with-a-long-app-supplied-OSC-window-title-that-would-hide-trust · provider-managed ({state})"
                );
                let mut surface = Surface::new(80, 3);
                draw_card(
                    &mut surface,
                    Rect {
                        x: 0,
                        y: 0,
                        cols: 80,
                        rows: 3,
                    },
                    &title,
                    &style,
                );
                let rendered = row_text(&mut surface, 0);
                assert!(rendered.contains(expected), "{program} {state}: {rendered}");
                assert!(rendered.contains(program), "{program} {state}: {rendered}");
            }
        }

        let mut narrow = Surface::new(24, 3);
        draw_card(
            &mut narrow,
            Rect {
                x: 0,
                y: 0,
                cols: 24,
                rows: 3,
            },
            "long-app-title · provider-managed (unverified)",
            &style,
        );
        let rendered = row_text(&mut narrow, 0);
        assert!(rendered.contains("unverified"), "{rendered}");
        assert!(!rendered.contains("long-app-title"), "{rendered}");
    }
}
