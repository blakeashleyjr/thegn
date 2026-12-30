//! The Lead indicator pinned to the bottom of the right panel (batch 180).
//! Pure: formats the cached `LeadBar` into rows; chrome.rs reserves the rows,
//! paints them and resolves clicks.

use thegn_core::lead_bar::{LeadBar, LeadState};
use thegn_core::theme::StateRole;

use crate::chrome::S;
use crate::seg::{self, Line, Seg, Tok, seg, sp};

use super::PanelHit;
use super::sections::PanelRow;

#[derive(Debug, Clone, Default)]
pub(crate) struct LeadFoot {
    pub rows: Vec<PanelRow>,
    /// (row index within `rows`, panel-relative x range) of the approvals chip.
    pub approvals: Option<(usize, std::ops::Range<usize>)>,
}

pub(crate) fn footer(
    bar: &LeadBar,
    cols: usize,
    rows: usize,
    jump_chord: &str,
    review_chord: &str,
) -> LeadFoot {
    let height = thegn_core::lead_bar::height(cols, rows);
    if height == 0 {
        return LeadFoot::default();
    }

    let g = crate::caps::active_glyphs();
    let mark = bar.state.mark(g);
    let (mark_tok, word_tok) = match bar.state {
        LeadState::Working => (Tok::Slot(S::ActivityActive), Tok::Slot(S::Text)),
        LeadState::Idle | LeadState::NotStarted => (Tok::Slot(S::Dim), Tok::Slot(S::Text)),
        LeadState::Disabled => {
            return LeadFoot {
                rows: foot_rows(disabled_lines(cols, height, jump_chord, g)),
                approvals: None,
            };
        }
        LeadState::WaitingOnYou => (Tok::State(StateRole::Warn), Tok::State(StateRole::Warn)),
        LeadState::Unknown => (
            Tok::State(StateRole::Unknown),
            Tok::State(StateRole::Unknown),
        ),
        LeadState::Error => (Tok::State(StateRole::Crit), Tok::State(StateRole::Crit)),
    };

    let narrow = cols < 60;
    let chip = approval_seg(bar, g, narrow || height == 1);
    let chip_width = chip
        .as_ref()
        .map(|s| seg::seg_width(std::slice::from_ref(s)));

    let lanes = match bar.lanes {
        Some(meter) => {
            let tok = if meter.full() {
                Tok::State(StateRole::Warn)
            } else {
                Tok::Slot(S::Text)
            };
            vec![seg(Tok::Slot(S::Dim), "lanes "), seg(tok, meter.text())]
        }
        None => vec![seg(Tok::State(StateRole::Unknown), "lanes ?")],
    };
    let spawns = spawn_segs(bar, narrow);

    let mut status = vec![
        sp(1),
        seg(mark_tok, mark),
        sp(1),
        seg(word_tok, bar.state.word()),
    ];
    if let Some(chip) = chip {
        status.extend([sp(2), chip]);
    }
    if let Some(pause) = pause_chip(bar, narrow) {
        status.extend([sp(2), pause]);
    }
    status.extend([sp(2)]);
    status.extend(lanes);
    let lanes_end = status.len();
    status.extend([sp(2)]);
    status.extend(spawns);
    if let Some(all_lanes) = all_lanes_seg(bar)
        && seg::seg_width(&status) + seg::seg_width(std::slice::from_ref(&all_lanes)) <= cols
    {
        status.insert(lanes_end, all_lanes);
    }

    let chip_start = seg::seg_width(&[
        sp(1),
        seg(mark_tok, mark),
        sp(1),
        seg(word_tok, bar.state.word()),
        sp(2),
    ]);

    let line_a = Line::segs(status);
    let line_b = Line::split(
        last_segs(bar, g),
        hint_segs(bar, jump_chord, review_chord, narrow, g),
    );
    let (single, single_approvals) = single_line(
        seg(mark_tok, mark),
        seg(word_tok, bar.state.word()),
        lanes_for_single(bar),
        all_lanes_seg(bar),
        chip_for_single(bar, g),
        pause_chip(bar, true),
        cols,
    );
    let lines = match height {
        1 => vec![Line::segs(single)],
        2 => vec![line_a, line_b],
        _ => vec![header_rule(cols, g), line_a, line_b],
    };

    let approvals = if height == 1 {
        single_approvals.map(|range| (0, range))
    } else {
        chip_width.map(|width| {
            let row = height - 2;
            (row, chip_start..chip_start + width)
        })
    };
    LeadFoot {
        rows: foot_rows(lines),
        approvals,
    }
}

/// Footer rows: every one jumps to the Lead (or its setup) on click.
fn foot_rows(lines: Vec<Line>) -> Vec<PanelRow> {
    lines
        .into_iter()
        .map(|line| {
            PanelRow::plain(line)
                .with_hit(PanelHit::LeadJump)
                .with_bg(Tok::Slot(S::Panel2))
        })
        .collect()
}

/// The `LEAD` rule heading the three-row footer.
fn header_rule(cols: usize, g: &thegn_core::termcaps::GlyphSet) -> Line {
    Line::segs(vec![
        sp(1),
        seg(Tok::Slot(S::Dim), "LEAD").bold(),
        sp(1),
        seg(Tok::Slot(S::Border), g.box_h.repeat(cols.saturating_sub(7))),
    ])
}

/// The footer while the stable channel clamps `[lead]` off: the state and the
/// chord that opens the setup which enables the preview. No meters or chip.
fn disabled_lines(
    cols: usize,
    height: usize,
    jump_chord: &str,
    g: &thegn_core::termcaps::GlyphSet,
) -> Vec<Line> {
    let ghost = Tok::Slot(S::Ghost2);
    let status = vec![
        sp(1),
        seg(ghost, LeadState::Disabled.mark(g)),
        sp(1),
        seg(ghost, LeadState::Disabled.word()),
    ];
    if height == 1 {
        // The longest form that fits: name and hint, name, bare state.
        let mut named = vec![sp(1), seg(Tok::Slot(S::Dim), "LEAD").bold()];
        named.extend(status.iter().cloned());
        let mut hinted = named.clone();
        hinted.extend([
            seg(Tok::Slot(S::Ghost3), format!(" {} ", g.middot)),
            seg(Tok::Slot(S::Dim), jump_chord),
            seg(ghost, " to enable preview"),
        ]);
        let line = [hinted, named]
            .into_iter()
            .find(|line| seg::seg_width(line) <= cols)
            .unwrap_or_else(|| seg::cut(&status, cols));
        return vec![Line::segs(line)];
    }
    let mut lines = vec![
        Line::segs(status),
        Line::split(
            vec![seg(ghost, "[lead] needs preview = true")],
            vec![
                seg(Tok::Slot(S::Dim), jump_chord),
                seg(ghost, " to enable preview"),
                sp(1),
            ],
        ),
    ];
    if height > 2 {
        lines.insert(0, header_rule(cols, g));
    }
    lines
}

fn approval_seg(bar: &LeadBar, g: &thegn_core::termcaps::GlyphSet, narrow: bool) -> Option<Seg> {
    if let Some(text) = bar.approvals_text() {
        if narrow {
            Some(Seg::chip(
                Tok::State(StateRole::Warn),
                format!(
                    " {} {} ",
                    g.attention,
                    bar.approvals_short().unwrap_or_default()
                ),
            ))
        } else {
            Some(Seg::chip(
                Tok::State(StateRole::Warn),
                format!(" {} {} ", g.attention, text),
            ))
        }
    } else if bar.approvals.is_none() {
        Some(seg(
            Tok::State(StateRole::Unknown),
            format!("{} ?", g.attention),
        ))
    } else {
        None
    }
}

/// The amber kill-switch chip shown beside the Lead's own state word.
fn pause_chip(bar: &LeadBar, narrow: bool) -> Option<Seg> {
    bar.automations_paused.then(|| {
        let text = if narrow {
            " auto paused "
        } else {
            " automations paused "
        };
        Seg::chip(Tok::State(StateRole::Warn), text)
    })
}

fn spawn_segs(bar: &LeadBar, narrow: bool) -> Vec<Seg> {
    let Some(meter) = bar.spawns else {
        return if narrow {
            vec![seg(Tok::State(StateRole::Unknown), "?")]
        } else {
            vec![
                seg(Tok::Slot(S::Dim), "spawns "),
                seg(Tok::State(StateRole::Unknown), "?"),
            ]
        };
    };
    let width = if narrow { 5 } else { 8 };
    let (bar_s, track) = crate::caps::bar_track(meter.frac(), width);
    let bar_tok = if meter.full() {
        Tok::State(StateRole::Crit)
    } else if meter.frac() >= 0.75 {
        Tok::State(StateRole::Warn)
    } else {
        Tok::State(StateRole::Ok)
    };
    let mut out = Vec::new();
    if !narrow {
        out.push(seg(Tok::Slot(S::Dim), "spawns "));
    }
    out.extend([
        seg(bar_tok, bar_s),
        seg(Tok::Slot(S::Ghost3), track),
        sp(1),
        seg(Tok::Slot(S::Dim), meter.text()),
    ]);
    out
}

fn last_segs(bar: &LeadBar, g: &thegn_core::termcaps::GlyphSet) -> Vec<Seg> {
    if bar.state == LeadState::Error {
        return vec![
            seg(Tok::State(StateRole::Crit), g.cross),
            seg(
                Tok::State(StateRole::Crit),
                format!(" {}", bar.error.as_deref().unwrap_or("error")),
            ),
        ];
    }
    match (&bar.last, &bar.last_age) {
        (Some(last), Some(age)) => vec![
            seg(Tok::Slot(S::Dim), last),
            seg(Tok::Slot(S::Ghost3), format!(" {} ", g.middot)),
            seg(Tok::Slot(S::Ghost2), age),
        ],
        _ => vec![seg(Tok::Slot(S::Ghost2), "no Lead activity yet")],
    }
}

fn hint_segs(
    bar: &LeadBar,
    jump_chord: &str,
    review_chord: &str,
    narrow: bool,
    g: &thegn_core::termcaps::GlyphSet,
) -> Vec<Seg> {
    if bar.state == LeadState::NotStarted {
        // `FrameModel::chord` yields the action id when nothing is bound.
        let chord = (jump_chord != "jump-lead").then_some(jump_chord);
        return vec![
            seg(Tok::Slot(S::Text), thegn_core::lead_bar::start_cta(chord)),
            sp(1),
        ];
    }
    let mut out = Vec::new();
    if bar.state == LeadState::WaitingOnYou {
        out.extend([
            seg(Tok::Slot(S::Dim), review_chord),
            seg(Tok::Slot(S::Ghost2), " review"),
            seg(Tok::Slot(S::Ghost3), format!(" {} ", g.middot)),
        ]);
    } else if !narrow {
        let command = if bar.automations_paused {
            "thegn lead resume"
        } else {
            "thegn lead pause"
        };
        out.extend([
            seg(Tok::Slot(S::Dim), command),
            seg(Tok::Slot(S::Ghost3), format!(" {} ", g.middot)),
        ]);
    }
    if !out.is_empty() {
        out.push(seg(Tok::Slot(S::Dim), jump_chord));
        out.push(seg(Tok::Slot(S::Ghost2), " jump"));
    } else {
        out.push(seg(Tok::Slot(S::Dim), jump_chord));
    }
    out.push(sp(1));
    out
}

/// ` all N` after the lanes meter: exact occupied dispatch count across all
/// launchers. Callers add it only where the whole row still fits.
fn all_lanes_seg(bar: &LeadBar) -> Option<Seg> {
    bar.all_lanes
        .filter(|count| *count > 0)
        .map(|n| seg(Tok::Slot(S::Dim), format!(" all {n}")))
}

fn lanes_for_single(bar: &LeadBar) -> Vec<Seg> {
    match bar.lanes {
        Some(meter) => {
            let tok = if meter.full() {
                Tok::State(StateRole::Warn)
            } else {
                Tok::Slot(S::Text)
            };
            vec![seg(Tok::Slot(S::Dim), "lanes "), seg(tok, meter.text())]
        }
        None => vec![seg(Tok::State(StateRole::Unknown), "lanes ?")],
    }
}

fn chip_for_single(bar: &LeadBar, g: &thegn_core::termcaps::GlyphSet) -> Option<Seg> {
    if bar.approvals_text().is_some() {
        Some(Seg::chip(
            Tok::State(StateRole::Warn),
            format!(
                " {} {} ",
                g.attention,
                bar.approvals_short().unwrap_or_default()
            ),
        ))
    } else if bar.approvals.is_none() {
        Some(seg(
            Tok::State(StateRole::Unknown),
            format!("{} ?", g.attention),
        ))
    } else {
        None
    }
}

/// The one-row footer: `LEAD`, mark, state word, approvals chip, pause chip,
/// lanes (docs/help/lead.md "The indicator").
fn single_line(
    mark: Seg,
    word: Seg,
    lanes: Vec<Seg>,
    all_lanes: Option<Seg>,
    chip: Option<Seg>,
    pause: Option<Seg>,
    cols: usize,
) -> (Vec<Seg>, Option<std::ops::Range<usize>>) {
    let mut out = vec![
        sp(1),
        seg(Tok::Slot(S::Dim), "LEAD").bold(),
        sp(1),
        mark,
        sp(1),
    ];
    let prefix_width = seg::seg_width(&out);
    let chip_width = chip
        .as_ref()
        .map(|chip| seg::seg_width(std::slice::from_ref(chip)))
        .unwrap_or(0);
    let word_width = if chip.is_some() {
        cols.saturating_sub(prefix_width + 2 + chip_width)
    } else if !lanes.is_empty() {
        cols.saturating_sub(prefix_width + 1)
    } else {
        cols.saturating_sub(prefix_width)
    };
    // The pause chip takes room from the word's slack, never from the word.
    let pause_width = pause
        .as_ref()
        .map_or(0, |pause| seg::seg_width(std::slice::from_ref(pause)) + 1);
    let word_len = seg::seg_width(std::slice::from_ref(&word));
    let word_width = word_width
        .saturating_sub(pause_width)
        .max(word_len.min(word_width));
    out.extend(seg::cut(std::slice::from_ref(&word), word_width));
    let approvals = if let Some(chip) = chip {
        out.push(sp(1));
        let start = seg::seg_width(&out);
        let width = seg::seg_width(std::slice::from_ref(&chip));
        out.push(chip);
        out.push(sp(1));
        Some(start..start + width)
    } else {
        if pause.is_some() || !lanes.is_empty() {
            out.push(sp(1));
        }
        None
    };
    if let Some(pause) = pause {
        let room = cols.saturating_sub(seg::seg_width(&out));
        out.extend(seg::cut(std::slice::from_ref(&pause), room));
        out.push(sp(1));
    }
    let used = seg::seg_width(&out);
    out.extend(seg::cut(&lanes, cols.saturating_sub(used)));
    if let Some(all_lanes) = all_lanes
        && used + seg::seg_width(&lanes) + seg::seg_width(std::slice::from_ref(&all_lanes)) <= cols
    {
        out.push(all_lanes);
    }
    (out, approvals)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::test_override::with_unicode;
    use crate::compositor::Rect;
    use thegn_core::lead_bar::{LeadState, Meter};
    use thegn_core::termcaps::UnicodeLevel;

    fn bar(state: LeadState, approvals: Option<u32>) -> LeadBar {
        LeadBar {
            state,
            automations_paused: false,
            tabs: 1,
            approvals,
            first_request: Some("THE-1 review".into()),
            lanes: Some(Meter { used: 2, limit: 4 }),
            all_lanes: None,
            spawns: Some(Meter { used: 3, limit: 8 }),
            last: Some("asked THE-1 review".into()),
            last_age: Some("2m".into()),
            error: None,
        }
    }

    fn text(line: &Line) -> String {
        match line {
            Line::Segs(segs) => segs.iter().map(|s| s.text.as_str()).collect(),
            Line::Split { l, r } | Line::SplitMinLeft { l, r, .. } => {
                l.iter().chain(r.iter()).map(|s| s.text.as_str()).collect()
            }
            _ => String::new(),
        }
    }

    #[test]
    fn footer_uses_height_boundaries() {
        assert!(
            footer(&bar(LeadState::Idle, None), 44, 6, "Alt i", "Alt I")
                .rows
                .is_empty()
        );
        assert_eq!(
            footer(&bar(LeadState::Idle, None), 44, 40, "Alt i", "Alt I")
                .rows
                .len(),
            2
        );
        let wide = footer(&bar(LeadState::Idle, None), 80, 40, "Alt i", "Alt I");
        assert_eq!(wide.rows.len(), 3);
        assert!(text(&wide.rows[0].line).contains("LEAD"));
        assert_eq!(
            footer(&bar(LeadState::Idle, None), 44, 12, "Alt i", "Alt I")
                .rows
                .len(),
            1
        );
    }

    #[test]
    fn disabled_footer_says_off_on_stable_with_enable_hint() {
        for (cols, rows, height) in [(80, 20, 3), (40, 20, 2), (60, 10, 1), (40, 10, 1)] {
            let foot = footer(&LeadBar::disabled(), cols, rows, "Alt i", "Alt I");
            assert_eq!(foot.rows.len(), height);
            assert!(foot.approvals.is_none());
            for row in &foot.rows {
                assert_eq!(row.hit, Some(PanelHit::LeadJump));
                assert_eq!(row.bg, Some(Tok::Slot(S::Panel2)));
            }
            let all = foot.rows.iter().map(|r| text(&r.line)).collect::<String>();
            assert!(all.contains("off on stable"), "{all:?}");
            let hinted = all.contains("Alt i to enable preview");
            if height > 1 {
                assert!(hinted, "{all:?}");
            } else {
                assert!(all.contains("LEAD"), "{all:?}");
                assert_eq!(hinted, cols == 60, "{all:?}");
            }
            for absent in ["lanes", "spawns", "approval", "no Lead activity yet"] {
                assert!(!all.contains(absent), "{absent}: {all:?}");
            }
        }
    }

    #[test]
    fn disabled_single_row_fits_narrow_panel() {
        let foot = footer(&LeadBar::disabled(), 20, 10, "Alt i", "Alt I");
        assert_eq!(foot.rows.len(), 1);
        let Line::Segs(segs) = &foot.rows[0].line else {
            panic!("single row is not a segment line");
        };
        assert!(seg::seg_width(segs) <= 20);
        assert!(text(&foot.rows[0].line).contains("off on stable"));
    }

    #[test]
    fn waiting_footer_records_approval_chip_and_hints() {
        let foot = footer(
            &bar(LeadState::WaitingOnYou, Some(2)),
            44,
            40,
            "Alt i",
            "Alt I",
        );
        assert!(text(&foot.rows[0].line).contains('2'));
        let (row, range) = foot.approvals.as_ref().expect("approval chip");
        assert_eq!(*row, 0);
        let line = match &foot.rows[*row].line {
            Line::Segs(segs) => segs,
            _ => panic!("status row is not a segment line"),
        };
        let mut x = 0;
        let inside: String = line
            .iter()
            .filter_map(|s| {
                let start = x;
                x += seg::seg_width(std::slice::from_ref(s));
                (start < range.end && range.start < x).then_some(s.text.as_str())
            })
            .collect();
        assert!(inside.contains(crate::caps::active_glyphs().attention));
        assert!(text(&foot.rows[1].line).contains("Alt I review"));
        assert!(text(&foot.rows[1].line).contains("Alt i"));
        assert!(range.start < range.end);
    }

    /// Regression (THE-4070): the needs-you hint read `y/n approve/reject`,
    /// keys that only work on an approval row inside Notifications.
    #[test]
    fn footer_never_shows_bare_yn() {
        for level in [UnicodeLevel::Ascii, UnicodeLevel::Full] {
            with_unicode(level, || {
                for state in [
                    LeadState::Working,
                    LeadState::Idle,
                    LeadState::NotStarted,
                    LeadState::WaitingOnYou,
                    LeadState::Unknown,
                    LeadState::Error,
                ] {
                    for (cols, rows) in [(22, 12), (44, 40), (80, 40)] {
                        let foot = footer(&bar(state, Some(2)), cols, rows, "Alt i", "Alt I");
                        assert!(!foot.rows.is_empty());
                        for row in &foot.rows {
                            let line = text(&row.line);
                            assert!(!line.contains("y/n"), "{state:?}: {line}");
                            assert!(!line.contains("approve/reject"), "{state:?}: {line}");
                        }
                    }
                }
            });
        }
    }

    /// Regression (THE-4047): reservations can make the budget meter larger
    /// than the occupied dispatch count, so the exact all-launcher count must
    /// be rendered independently instead of derived by subtraction.
    #[test]
    fn footer_shows_exact_all_launcher_count_alongside_budget_meter() {
        let mut reserved = bar(LeadState::Working, Some(0));
        reserved.lanes = Some(Meter { used: 2, limit: 2 });
        reserved.all_lanes = Some(1);
        let line = text(&footer(&reserved, 80, 40, "Alt i", "Alt I").rows[1].line);
        assert!(line.contains("lanes 2/2 all 1"), "{line:?}");

        let mut lead = bar(LeadState::Idle, Some(0));
        lead.lanes = Some(Meter { used: 0, limit: 2 });
        lead.all_lanes = Some(10);
        // Three rows, two rows, one row.
        for (cols, rows, status) in [(80, 40, 1), (44, 40, 0), (44, 12, 0)] {
            let foot = footer(&lead, cols, rows, "Alt i", "Alt I");
            let line = text(&foot.rows[status].line);
            assert!(line.contains("lanes 0/2 all 10"), "{cols}x{rows}: {line:?}");
        }
        // Too narrow for the suffix: the row is the one without it.
        let with = text(&footer(&lead, 22, 12, "Alt i", "Alt I").rows[0].line);
        for all_lanes in [Some(0), None] {
            lead.all_lanes = all_lanes;
            let line = text(&footer(&lead, 80, 40, "Alt i", "Alt I").rows[1].line);
            assert!(!line.contains("all "), "{all_lanes:?}: {line:?}");
            assert_eq!(
                with,
                text(&footer(&lead, 22, 12, "Alt i", "Alt I").rows[0].line)
            );
        }
    }

    /// Regression: the one-row footer (rows < 16) dropped the state word the
    /// help documents, so idle, paused and not started all read as a bare
    /// hollow dot (each state now has its own mark). The approvals hit range
    /// must still cover the chip.
    #[test]
    fn single_row_footer_shows_state_word_and_tracks_the_chip() {
        for state in [LeadState::Idle, LeadState::NotStarted] {
            let foot = footer(&bar(state, Some(0)), 44, 12, "Alt i", "Alt I");
            assert_eq!(foot.rows.len(), 1);
            assert!(
                text(&foot.rows[0].line).contains(state.word()),
                "{state:?}: {}",
                text(&foot.rows[0].line)
            );
        }
        let foot = footer(
            &bar(LeadState::WaitingOnYou, Some(2)),
            44,
            12,
            "Alt i",
            "Alt I",
        );
        let line = text(&foot.rows[0].line);
        assert!(line.contains("needs you"), "{line}");
        let (row, range) = foot.approvals.expect("approval chip");
        assert_eq!(row, 0);
        let Line::Segs(segs) = &foot.rows[0].line else {
            panic!("single row is not a segment line");
        };
        let mut x = 0;
        let chip: String = segs
            .iter()
            .filter_map(|s| {
                let start = x;
                x += seg::seg_width(std::slice::from_ref(s));
                (start >= range.start && x <= range.end).then_some(s.text.as_str())
            })
            .collect();
        assert!(chip.contains('2'), "{chip:?} in {line:?}");
        assert!(
            chip.contains(crate::caps::active_glyphs().attention),
            "{chip:?}"
        );
    }

    /// Regression: the one-row footer painted the state word flush against
    /// the mark (" LEAD oidle" in ASCII), unlike the two- and three-row
    /// status line, which separates them with a space.
    #[test]
    fn single_row_footer_separates_mark_from_state_word() {
        with_unicode(UnicodeLevel::Ascii, || {
            let g = crate::caps::active_glyphs();
            for state in [
                LeadState::Idle,
                LeadState::Working,
                LeadState::WaitingOnYou,
            ] {
                let mark = state.mark(g);
                let foot = footer(&bar(state, Some(0)), 44, 12, "Alt i", "Alt I");
                let line = text(&foot.rows[0].line);
                let expected = format!(" LEAD {mark} {}", state.word());
                assert!(line.starts_with(&expected), "{line:?}");
            }
        });
    }

    #[test]
    fn compact_ascii_footer_fits_and_routes_the_whole_approval_chip() {
        with_unicode(UnicodeLevel::Ascii, || {
            let lead = bar(LeadState::WaitingOnYou, Some(99));
            let foot = footer(&lead, 22, 12, "Alt i", "Alt I");
            let (row, range) = foot.approvals.expect("approval chip");
            assert_eq!(row, 0);

            let mut rendered = termwiz::surface::Surface::new(22, 1);
            crate::seg::draw_line(
                &mut rendered,
                0,
                0,
                22,
                &foot.rows[0].line,
                Tok::Slot(S::Panel2),
            );
            let rendered = rendered.screen_chars_to_string();
            assert!(rendered.contains("99"), "{rendered:?}");
            assert!(rendered.contains("..."), "{rendered:?}");
            // 99 is the capped count, rendered as `99+`.
            assert_eq!(&rendered[range.clone()], " ! 99+ ");

            let model = crate::chrome::FrameModel {
                sidebar_status: crate::sidebar::SidebarStatus {
                    lead: Some(lead),
                    ..Default::default()
                },
                ..Default::default()
            };
            let ui = crate::panel::PanelUi::default();
            let rect = Rect::full(22, 12);
            for x in range.clone() {
                assert_eq!(
                    crate::chrome::panel_hit_at(&model, &ui, rect, x, rect.y + rect.rows - 1,),
                    Some(PanelHit::LeadApprovals),
                    "chip cell {x}"
                );
            }
            assert_eq!(
                crate::chrome::panel_hit_at(
                    &model,
                    &ui,
                    rect,
                    range.start - 1,
                    rect.y + rect.rows - 1,
                ),
                Some(PanelHit::LeadJump)
            );
            assert_eq!(
                crate::chrome::panel_hit_at(&model, &ui, rect, range.end, rect.y + rect.rows - 1,),
                Some(PanelHit::LeadJump)
            );
        });
    }

    #[test]
    fn not_started_footer_offers_start_matching_the_sidebar() {
        let cta = thegn_core::lead_bar::start_cta(Some("Alt i"));
        let lead = bar(LeadState::NotStarted, Some(0));
        for cols in [44, 80] {
            let foot = footer(&lead, cols, 40, "Alt i", "Alt I");
            let line = text(&foot.rows.last().expect("hint row").line);
            assert!(line.contains(&cta), "{cols}: {line:?}");
            assert!(!line.contains("thegn lead pause"), "{line:?}");
        }
        let unbound = footer(&lead, 80, 40, "jump-lead", "Alt I");
        assert!(text(&unbound.rows[2].line).contains("click to start"));
    }

    #[test]
    fn paused_working_lead_shows_state_and_chip() {
        let mut lead = bar(LeadState::Working, Some(2));
        let unpaused = footer(&lead, 80, 40, "Alt i", "Alt I");
        lead.automations_paused = true;
        let foot = footer(&lead, 80, 40, "Alt i", "Alt I");
        let status = text(&foot.rows[1].line);
        assert!(status.contains("working"), "{status:?}");
        assert!(status.contains("automations paused"), "{status:?}");
        assert_eq!(foot.approvals, unpaused.approvals);
        assert!(text(&foot.rows[2].line).contains("thegn lead resume"));
    }

    #[test]
    fn paused_not_started_lead_shows_state_and_chip() {
        let mut lead = bar(LeadState::NotStarted, Some(0));
        lead.automations_paused = true;
        let wide = text(&footer(&lead, 80, 40, "Alt i", "Alt I").rows[1].line);
        assert!(wide.contains("not started"), "{wide:?}");
        assert!(wide.contains("automations paused"), "{wide:?}");

        lead.approvals = Some(2);
        let foot = footer(&lead, 44, 12, "Alt i", "Alt I");
        let line = text(&foot.rows[0].line);
        assert!(line.contains("not started"), "{line:?}");
        assert!(line.contains("auto paused"), "{line:?}");
        let (_, range) = foot.approvals.expect("approval chip");
        let Line::Segs(segs) = &foot.rows[0].line else {
            panic!("single row is not a segment line");
        };
        let mut x = 0;
        let chip: String = segs
            .iter()
            .filter_map(|s| {
                let start = x;
                x += seg::seg_width(std::slice::from_ref(s));
                (start >= range.start && x <= range.end).then_some(s.text.as_str())
            })
            .collect();
        assert!(chip.contains('2'), "{chip:?} in {line:?}");
    }

    #[test]
    fn not_started_word_is_normal_contrast() {
        let lead = bar(LeadState::NotStarted, Some(0));
        let foot = footer(&lead, 80, 40, "Alt i", "Alt I");
        let Line::Segs(segs) = &foot.rows[1].line else {
            panic!("status row is not a segment line");
        };
        let word = segs
            .iter()
            .find(|s| s.text == "not started")
            .expect("state word");
        assert_eq!(word.fg, Tok::Slot(S::Text));
    }

    #[test]
    fn rows_have_panel_background_and_jump_hits() {
        for row in &footer(&bar(LeadState::Idle, None), 80, 40, "Alt i", "Alt I").rows {
            assert_eq!(row.bg, Some(Tok::Slot(S::Panel2)));
            assert_eq!(row.hit, Some(PanelHit::LeadJump));
        }
    }

    #[test]
    fn ascii_footer_uses_ascii_glyphs() {
        with_unicode(UnicodeLevel::Ascii, || {
            let foot = footer(&bar(LeadState::Working, Some(1)), 44, 40, "Alt i", "Alt I");
            let all = foot.rows.iter().map(|r| text(&r.line)).collect::<String>();
            assert!(!all.chars().any(|c| ('\u{2500}'..='\u{259f}').contains(&c)));
            assert!(all.contains('='));
        });
    }

    #[test]
    fn error_footer_shows_error_instead_of_last_action() {
        let mut lead = bar(LeadState::Error, None);
        lead.error = Some("launch failed".into());
        let foot = footer(&lead, 44, 40, "Alt i", "Alt I");
        assert!(text(&foot.rows[1].line).contains("launch failed"));
        assert!(!text(&foot.rows[1].line).contains("asked THE-1"));
    }

    #[test]
    fn chrome_hits_reserve_and_route_footer_rows() {
        let lead = bar(LeadState::WaitingOnYou, Some(2));
        let model = crate::chrome::FrameModel {
            sidebar_status: crate::sidebar::SidebarStatus {
                lead: Some(lead.clone()),
                ..Default::default()
            },
            ..Default::default()
        };
        let ui = crate::panel::PanelUi::default();
        let rect = Rect::full(44, 40);
        let foot = footer(&lead, rect.cols, rect.rows, "Alt i", "Alt I");
        assert_eq!(
            crate::chrome::panel_hit_at(&model, &ui, rect, 3, rect.y + rect.rows - 1,),
            Some(PanelHit::LeadJump)
        );
        let (_, range) = foot.approvals.unwrap();
        assert_eq!(
            crate::chrome::panel_hit_at(&model, &ui, rect, range.start, rect.y + rect.rows - 2,),
            Some(PanelHit::LeadApprovals)
        );
        let no_lead = crate::chrome::FrameModel::default();
        assert_eq!(
            crate::chrome::panel_hits(&no_lead, &ui, rect),
            crate::panel::frame::build_panel(&no_lead, &ui, rect.cols, rect.rows, false)
                .rows
                .iter()
                .enumerate()
                .filter_map(|(i, row)| row.hit.map(|hit| (rect.y + i, hit)))
                .collect::<Vec<_>>()
        );
    }
}
