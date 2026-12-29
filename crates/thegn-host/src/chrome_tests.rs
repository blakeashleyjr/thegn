use super::*;
use crate::emulator::AlacrittyEmulator;
use crate::layout;
use crate::panel::hints::panel_help_pairs;
use crate::sidebar_view::{build_sidebar, draw_sidebar, hit_rows, row_at, scroll_to_reveal};

#[test]
fn zone_catalog_keeps_the_picker_remainder_accurate_past_sixty_four_zones() {
    use thegn_core::store::ZoneStore;

    let temp = tempfile::tempdir().unwrap();
    let db =
        thegn_core::db::Db::open_at_allowing_older_build(&temp.path().join("state.db")).unwrap();
    for index in 0..100 {
        db.create_zone(&format!("zone-{index:03}"), index).unwrap();
    }

    let catalog = ZoneCatalog::read(&db);
    assert_eq!(catalog.names.len(), 100);
    let menu = crate::zone_ui::pick_menu(&catalog, None);
    assert_eq!(
        menu.items().last().unwrap().label,
        "+80 more: thegn zone assign"
    );
}

#[test]
fn panel_key_reference_blocks_render_only_on_help_or_an_empty_panel() {
    let content = crate::panel::PanelUi::default();
    assert!(!panel_reference_blocks_allowed(&content));

    let help = crate::panel::PanelUi {
        tab: crate::panel::PanelTab::Help,
        ..Default::default()
    };
    assert!(panel_reference_blocks_allowed(&help));

    let empty = crate::panel::PanelUi {
        order: Vec::new(),
        ..Default::default()
    };
    assert!(panel_reference_blocks_allowed(&empty));

    let rect = Rect {
        x: 0,
        y: 0,
        cols: 44,
        rows: 40,
    };
    let mut model = layout_hint_model();
    model.keyhints = vec![
        ("Alt-1".into(), "next tab".into()),
        ("Alt-n".into(), "next row".into()),
    ];
    model.keyhints.push(("↵".to_string(), "open".to_string()));
    let mut surface = Surface::new(44, 40);
    draw_panel(&mut surface, rect, &model, &content);
    let rendered = surface.screen_chars_to_string();
    assert!(rendered.contains("NAVIGATE"));
    assert!(!rendered.contains("PANE KEYS"));
    assert!(!rendered.contains("LAYOUT KEYS"));

    let mut help_model = model.clone();
    help_model.panel_focused = false;
    help_model.center_focused = true;
    let mut surface = Surface::new(44, 40);
    draw_panel(&mut surface, rect, &help_model, &content);
    let rendered = surface.screen_chars_to_string();
    // Center focused on a content tab: the context block would be PANE KEYS,
    // which a content tab suppresses; NAVIGATE belongs to a focused panel.
    assert!(!rendered.contains("NAVIGATE"));
    assert!(!rendered.contains("PANE KEYS"));
    assert!(!rendered.contains("LAYOUT KEYS"));

    let mut surface = Surface::new(44, 40);
    draw_panel(&mut surface, rect, &help_model, &help);
    let rendered = surface.screen_chars_to_string();
    assert!(rendered.contains("PANE KEYS"));
    assert!(rendered.contains("LAYOUT KEYS"));

    let mut surface = Surface::new(44, 40);
    draw_panel(&mut surface, rect, &help_model, &empty);
    let rendered = surface.screen_chars_to_string();
    assert!(rendered.contains("PANE KEYS"));
    assert!(rendered.contains("LAYOUT KEYS"));
}

#[test]
fn layout_hint_label_budget_matches_the_rendered_keycap_padding() {
    let mut model = layout_hint_model();
    model
        .chord_hints
        .insert("resize-left".into(), "Ctrl Alt Shift Left".into());
    let pairs = crate::panel::layout_hints::rows(&model, 30, 4);
    let resize_index = pairs
        .iter()
        .position(|(chord, label)| chord.starts_with("Ctrl") && label.ends_with('…'))
        .expect("resize hint is clipped to the producer's width budget");
    let expected_label = &pairs[resize_index].1;

    let rect = Rect::full(30, pairs.len() + 1);
    let mut surface = Surface::new(rect.cols, rect.rows);
    draw_panel_hints(&mut surface, rect, " LAYOUT KEYS ", &pairs);

    assert!(
        lines(&surface)[resize_index + 1].contains(expected_label),
        "label {expected_label:?} must survive painter fitting: {:?}",
        lines(&surface)[resize_index + 1]
    );
}

fn lines(s: &Surface) -> Vec<String> {
    s.screen_chars_to_string()
        .lines()
        .map(|l| l.to_string())
        .collect()
}

#[test]
fn frame_does_not_panic_for_all_sizes_1_to_40_by_1_to_12() {
    use unicode_width::UnicodeWidthStr;

    let model = FrameModel {
        worktree: "界界界界界界界界界界界界界界界界".into(),
        status: "界界界界界界界界界界界界界界界界".into(),
        ..FrameModel::default()
    };
    let center = crate::center::CenterTree::Leaf(1);
    let emulator = AlacrittyEmulator::new(12, 40, 0);
    for cols in 1..=40 {
        for rows in 1..=12 {
            let chrome = layout::compute(cols, rows, true, true);
            let mut surface = Surface::new(cols, rows);
            render_tab(
                &mut surface,
                &chrome,
                &center,
                1,
                &model,
                &crate::panel::PanelUi::default(),
                |id| (id == 1).then_some(&emulator as &dyn PaneEmulator),
                &|_| String::new(),
                &|_| None,
            );
            for (y, line) in lines(&surface).iter().enumerate() {
                assert_eq!(
                    UnicodeWidthStr::width(line.as_str()),
                    cols,
                    "row {y} at {cols}x{rows}: {line:?}"
                );
            }
        }
    }
}

#[test]
fn too_small_shows_message() {
    let center = crate::center::CenterTree::Leaf(1);
    for (cols, rows, expected) in [(5, 5, "Termi"), (20, 4, "Terminal too small")] {
        let chrome = layout::compute(cols, rows, true, true);
        let mut surface = Surface::new(cols, rows);
        render_tab(
            &mut surface,
            &chrome,
            &center,
            1,
            &FrameModel::default(),
            &crate::panel::PanelUi::default(),
            |_| None,
            &|_| String::new(),
            &|_| None,
        );
        assert!(
            surface.screen_chars_to_string().contains(expected),
            "fallback at {cols}x{rows}"
        );
    }

    let chrome = layout::compute(20, 5, true, true);
    let mut surface = Surface::new(20, 5);
    render_tab(
        &mut surface,
        &chrome,
        &center,
        1,
        &FrameModel::default(),
        &crate::panel::PanelUi::default(),
        |_| None,
        &|_| String::new(),
        &|_| None,
    );
    let rendered = surface.screen_chars_to_string();
    assert!(!rendered.contains("Terminal too small"));
    assert!(
        rendered.contains("thegn"),
        "normal chrome at 20x5: {rendered:?}"
    );
}

#[test]
fn pane_and_chrome_clipping_preserve_whole_wide_glyphs_and_edges() {
    let chrome = layout::compute(24, 8, false, false);
    let center = crate::center::CenterTree::Leaf(1);
    let content = center.layout_framed(chrome.center)[0].2;
    let mut emulator = AlacrittyEmulator::new(chrome.center.rows as u16, 40, 0);
    let pane_prefix = "A".repeat(content.cols.saturating_sub(1));
    emulator.advance(format!("{pane_prefix}界").as_bytes());
    let mut surface = Surface::new(24, 8);
    render_tab(
        &mut surface,
        &chrome,
        &center,
        1,
        &FrameModel::default(),
        &crate::panel::PanelUi::default(),
        |id| (id == 1).then_some(&emulator as &dyn PaneEmulator),
        &|_| String::new(),
        &|_| None,
    );
    let row = surface
        .screen_chars_to_string()
        .lines()
        .nth(content.y)
        .unwrap()
        .to_string();
    assert!(row.contains(&pane_prefix));
    assert!(
        !row.contains('界'),
        "wide pane glyph crossed its clip edge: {row:?}"
    );
    assert_eq!(
        surface.screen_cells()[content.y][chrome.center.x + chrome.center.cols - 1].str(),
        "│"
    );

    let mut chrome_surface = Surface::new(5, 1);
    draw_text(
        &mut chrome_surface,
        0,
        0,
        "AB界",
        col(S::Text),
        col(S::Bg0),
        3,
    );
    draw_text(&mut chrome_surface, 4, 0, "│", col(S::Text), col(S::Bg0), 1);
    let chrome_row = chrome_surface.screen_chars_to_string();
    assert!(chrome_row.contains("AB"));
    assert!(
        !chrome_row.contains('界'),
        "wide chrome glyph crossed its clip edge"
    );
    assert_eq!(chrome_surface.screen_cells()[0][4].str(), "│");
}

#[test]
fn huge_terminal_layout_invariants() {
    let center = crate::center::CenterTree::Leaf(1);
    for (cols, rows) in [(80, 24), (120, 40), (200, 60), (400, 120)] {
        let chrome = layout::compute_full(
            cols,
            rows,
            true,
            true,
            false,
            layout::PanelWidth::Normal,
            24,
            true,
            0.6,
            0,
            false,
        );
        let within = |rect: Rect| {
            rect.x <= cols
                && rect.y <= rows
                && rect.cols <= cols.saturating_sub(rect.x)
                && rect.rows <= rows.saturating_sub(rect.y)
        };

        assert!(within(chrome.masthead));
        assert!(within(chrome.divider));
        assert!(within(chrome.statusbar));
        assert!(within(chrome.center_tabs));
        assert!(within(chrome.center));
        assert!(
            chrome.sidebar.is_some_and(&within),
            "sidebar missing at {cols}x{rows}"
        );
        assert_eq!(
            chrome.panel.is_some_and(&within),
            cols >= layout::PANEL_MIN_COLS,
            "unexpected panel visibility at {cols}x{rows}"
        );
        assert!(
            chrome.strip.is_some_and(&within),
            "strip missing at {cols}x{rows}"
        );
        assert!(chrome.sep_left.is_some_and(|x| x < cols));
        assert_eq!(
            chrome.sep_right.is_some_and(|x| x < cols),
            cols >= layout::PANEL_MIN_COLS,
            "unexpected right separator visibility at {cols}x{rows}"
        );

        let frames = center.layout_framed(chrome.center);
        assert!(!frames.is_empty(), "no pane frame at {cols}x{rows}");
        for (_, frame, content) in frames {
            assert!(within(frame), "pane frame outside terminal: {frame:?}");
            assert!(
                within(content),
                "pane content outside terminal: {content:?}"
            );
        }

        let mut emulator = AlacrittyEmulator::new(rows as u16, chrome.center.cols as u16, 0);
        emulator.advance(b"PANE");
        let mut surface = Surface::new(cols, rows);
        render_tab(
            &mut surface,
            &chrome,
            &center,
            1,
            &FrameModel::default(),
            &crate::panel::PanelUi::default(),
            |id| (id == 1).then_some(&emulator as &dyn PaneEmulator),
            &|_| String::new(),
            &|_| None,
        );
        assert!(surface.screen_chars_to_string().contains("PANE"));
    }
}

#[test]
fn panel_error_keeps_its_last_visible_line_above_the_retry_hint() {
    let mut surface = Surface::new(24, 5);
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 24,
        rows: 5,
    };
    let model = FrameModel {
        panel_error: Some("first error line has enough words to wrap into several lines".into()),
        ..FrameModel::default()
    };

    draw_panel(
        &mut surface,
        rect,
        &model,
        &crate::panel::PanelUi::default(),
    );

    let painted = lines(&surface);
    assert!(painted[3].contains("lines"));
    assert!(painted[4].contains("retry"));
}

/// While the panel shows an error (or the cold-switch skeleton) the accordion
/// frame is not on screen, so none of the panel hit tests may resolve a click
/// against its invisible tab bar, section rows or columns.
#[test]
fn panel_hit_tests_miss_while_the_frame_is_replaced_by_an_error_or_skeleton() {
    use crate::layout::PanelWidth;
    use crate::panel::gitui::GitView;
    use crate::panel::{CommitRow, PanelHit, PanelTab, PanelUi, Section};

    let rect = Rect {
        x: 0,
        y: 0,
        cols: 40,
        rows: 20,
    };
    let ui = PanelUi::default();
    let painted = FrameModel::default();
    // Control: the ordinary frame is clickable somewhere, including its tab bar.
    let any_hit = |model: &FrameModel| {
        (0..rect.rows).any(|y| {
            (0..rect.cols).any(|x| {
                panel_hit_at(model, &ui, rect, x, y).is_some()
                    || panel_tab_hit(model, &ui, rect, x, y).is_some()
                    || panel_rail_hit(model, &ui, rect, x, y).is_some()
                    || panel_column_at(model, &ui, rect, x, y).is_some()
                    || panel_drill_drag_hit(model, &ui, rect, x, y).is_some()
            })
        })
    };
    assert!(any_hit(&painted), "the default frame has click targets");
    assert!(
        (0..rect.cols).any(|x| panel_tab_hit(&painted, &ui, rect, x, rect.y).is_some()),
        "the default frame paints a clickable tab bar"
    );

    let errored = FrameModel {
        panel_error: Some("Terminal tabs have no worktree panel.".into()),
        ..FrameModel::default()
    };
    assert!(!any_hit(&errored), "an error screen has no frame targets");

    let pending = FrameModel {
        panel_pending: true,
        ..FrameModel::default()
    };
    assert!(!any_hit(&pending), "the skeleton has no frame targets");

    // Full non-Git layout: the rail is invisible to the default Normal
    // accordion fixture, so exercise its hit guard on its own.
    let rail_rect = Rect {
        x: 0,
        y: 0,
        cols: 80,
        rows: 24,
    };
    let rail_ui = PanelUi {
        width: PanelWidth::Full,
        tab: PanelTab::Work,
        open: Section::Pr,
        ..Default::default()
    };
    let rail_model = panel_model();
    let rail_frame = crate::panel::frame::build_panel(
        &rail_model,
        &rail_ui,
        rail_rect.cols,
        rail_rect.rows,
        rail_model.panel_focused,
    );
    let rail = rail_frame
        .rail
        .first()
        .expect("Full non-Git frame paints a clickable rail");
    let rail_x = rail_rect.x + rail.cols.start;
    let rail_y = rail_rect.y + rail.row;
    assert_eq!(
        panel_rail_hit(&rail_model, &rail_ui, rail_rect, rail_x, rail_y),
        Some(rail.section)
    );
    let rail_errored = FrameModel {
        panel_error: Some("Terminal tabs have no worktree panel.".into()),
        ..rail_model.clone()
    };
    let rail_pending = FrameModel {
        panel_pending: true,
        ..rail_model.clone()
    };
    for hidden in [&rail_errored, &rail_pending] {
        assert_eq!(
            panel_rail_hit(hidden, &rail_ui, rail_rect, rail_x, rail_y),
            None
        );
    }

    // Full Git layout: a drilled commit paints main-column drill rows, which
    // the default Normal accordion fixture never has.
    let git_rect = Rect {
        x: 7,
        y: 4,
        cols: 120,
        rows: 40,
    };
    let mut git_model = panel_model();
    git_model.panel.commits = vec![CommitRow {
        sha: "abcdef0123456789".into(),
        short: "abcdef0".into(),
        subject: "feat: hidden drill".into(),
        author: "Author".into(),
        date: 1_700_000_000,
        refs: String::new(),
        parents: vec![],
    }];
    let mut git_ui = PanelUi {
        width: PanelWidth::Full,
        open: Section::Commits,
        tab: PanelTab::Git,
        ..Default::default()
    };
    git_ui.git.focus = GitView::CommitFiles;
    git_ui.git.drilled_commit = Some(git_model.panel.commits[0].sha.clone());
    git_ui.git.commit_files_load = crate::panel::gitui::DocLoad::Ready;
    git_ui.git.commit_files = vec![("src/a.rs".into(), 2, 1)];
    let git_frame = crate::panel::frame::build_panel(
        &git_model,
        &git_ui,
        git_rect.cols,
        git_rect.rows,
        git_model.panel_focused,
    );
    let zone = git_frame
        .col_zone
        .expect("Full git drill frame has a two-column zone");
    let drill = git_frame
        .col_hits
        .iter()
        .find(|span| span.hit == PanelHit::GitDrill(0))
        .expect("drilled file row is in the main column");
    let drill_x = git_rect.x + zone.main.start;
    let drill_y = git_rect.y + drill.row;
    assert_eq!(
        panel_column_at(&git_model, &git_ui, git_rect, drill_x, drill_y),
        Some(crate::panel::frame::PanelColumn::Main)
    );
    assert!(
        panel_drill_drag_hit(&git_model, &git_ui, git_rect, drill_x, drill_y).is_some(),
        "the ordinary drilled frame resolves a drag row"
    );
    let git_errored = FrameModel {
        panel_error: Some("Terminal tabs have no worktree panel.".into()),
        ..git_model.clone()
    };
    let git_pending = FrameModel {
        panel_pending: true,
        ..git_model.clone()
    };
    for hidden in [&git_errored, &git_pending] {
        assert_eq!(
            panel_column_at(hidden, &git_ui, git_rect, drill_x, drill_y),
            None
        );
        assert_eq!(
            panel_drill_drag_hit(hidden, &git_ui, git_rect, drill_x, drill_y),
            None
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PanelGoldenState {
    Empty,
    Populated,
    Error,
}

fn panel_golden(tab: crate::panel::PanelTab, state: PanelGoldenState) {
    use crate::panel::{PanelTab, PanelUi, Section};
    use std::sync::Arc;

    let section = match tab {
        PanelTab::Git => Section::Changes,
        PanelTab::Work => Section::Pr,
        PanelTab::System => Section::Notifications,
        PanelTab::Help => Section::Help,
    };
    for cols in [32, 44] {
        let rect = Rect {
            x: 0,
            y: 0,
            cols,
            rows: 18,
        };
        let mut ui = PanelUi {
            tab,
            open: section,
            scroll: 0,
            ..Default::default()
        };
        let model = match state {
            PanelGoldenState::Empty => FrameModel::default(),
            PanelGoldenState::Populated => {
                let mut model = panel_model();
                model.panel.branch = format!("golden-{}", tab.label());
                match tab {
                    PanelTab::Git => {
                        model.panel.changes = (0..6)
                            .map(|index| crate::panel::ChangeRow {
                                status: "M".into(),
                                dir: "src/".into(),
                                name: format!("change-{index}.rs"),
                                path: format!("src/change-{index}.rs"),
                                added: 3,
                                deleted: 1,
                                ..Default::default()
                            })
                            .collect();
                    }
                    PanelTab::Work => {
                        model.panel.pr = Some(crate::panel::PrSummary {
                            number: 2925,
                            title: "Golden pull request".into(),
                            state: "OPEN".into(),
                            url: "https://example.test/pr/2925".into(),
                            is_draft: false,
                            review_decision: None,
                        });
                    }
                    PanelTab::System => {
                        model.panel.notifications = vec![thegn_core::notification::Notification {
                            id: 1,
                            kind: thegn_core::notification::NotificationKind::AgentFailed,
                            source_ref: "golden".into(),
                            message: "Golden note".into(),
                            created_at_ms: thegn_core::util::now(),
                            read: false,
                            worktree_path: String::new(),
                        }];
                    }
                    PanelTab::Help => {
                        let source = "---\nid: index\ntitle: Golden help\norder: 0\n---\n\n# Golden heading\n\nGolden help row zero.\n\nGolden help row one.\n\nGolden help row two.\n\nGolden help row three.\n";
                        let (registry, errors) =
                            thegn_core::help::HelpRegistry::build(&[source], &[]);
                        assert!(
                            errors.is_empty(),
                            "fixture help page must parse: {errors:?}"
                        );
                        ui.help.reg = Some(Arc::new(registry));
                        ui.scroll = 5;
                    }
                }
                model
            }
            PanelGoldenState::Error => FrameModel {
                panel_error: Some("golden panel failure".into()),
                ..FrameModel::default()
            },
        };
        let mut surface = Surface::new(rect.cols, rect.rows);
        draw_panel(&mut surface, rect, &model, &ui);
        let painted = lines(&surface);
        let rendered = painted.join("\n");

        match state {
            PanelGoldenState::Empty => {
                let expected = match tab {
                    PanelTab::Git => "working tree clean",
                    PanelTab::Work => "no pull request",
                    PanelTab::System => "inbox zero",
                    PanelTab::Help => "help registry not loaded",
                };
                assert!(
                    painted.iter().any(|row| row.contains(expected)),
                    "{tab:?} / {cols}: expected rendered text {expected:?}, got {rendered:?}"
                );
            }
            PanelGoldenState::Populated => {
                let expected = match tab {
                    // The normal-width change row clips the filename at both
                    // golden widths, but keeps the distinctive middle intact.
                    PanelTab::Git => "change-",
                    PanelTab::Work => "#2925",
                    // Notifications' body is below the 18-row frame budget;
                    // its unread summary remains visible in the accordion row.
                    PanelTab::System => "⚑ 1",
                    PanelTab::Help => "Golden help row one.",
                };
                assert!(
                    painted.iter().any(|row| row.trim().contains(expected)),
                    "{tab:?} / {cols}: expected rendered text {expected:?}, got {rendered:?}"
                );
                if tab == PanelTab::Help {
                    assert!(
                        !rendered.contains("Golden help row zero."),
                        "scroll 5 must start at the selected Help body row: {rendered:?}"
                    );
                }
            }
            PanelGoldenState::Error => {
                let error_row = format!("  {:<width$}", "golden panel failure", width = cols - 2);
                let retry_row = format!("  {:<width$}", "Switch to retry", width = cols - 2);
                assert_eq!(painted[1], error_row, "{tab:?} / {cols}: {rendered:?}");
                assert_eq!(painted[2], retry_row, "{tab:?} / {cols}: {rendered:?}");
            }
        }
    }
}

macro_rules! panel_golden_cases {
    ($($name:ident: $tab:ident, $state:ident;)*) => {
        const REGISTERED_PANEL_GOLDEN_CASES: &[(crate::panel::PanelTab, PanelGoldenState)] = &[
            $((crate::panel::PanelTab::$tab, PanelGoldenState::$state),)*
        ];
        $(
            #[test]
            fn $name() {
                panel_golden(
                    crate::panel::PanelTab::$tab,
                    PanelGoldenState::$state,
                );
            }
        )*
    };
}

panel_golden_cases! {
    panel_git_empty: Git, Empty;
    panel_git_populated: Git, Populated;
    panel_git_error: Git, Error;
    panel_work_empty: Work, Empty;
    panel_work_populated: Work, Populated;
    panel_work_error: Work, Error;
    panel_system_empty: System, Empty;
    panel_system_populated: System, Populated;
    panel_system_error: System, Error;
    panel_help_empty: Help, Empty;
    panel_help_populated: Help, Populated;
    panel_help_error: Help, Error;
}

#[test]
fn panel_golden_cases_cover_the_panel_tab_cycle() {
    use crate::panel::PanelTab;

    let mut tabs = vec![PanelTab::Git];
    let mut tab = PanelTab::Git.next();
    while tab != PanelTab::Git {
        tabs.push(tab);
        tab = tab.next();
    }
    let mut expected = Vec::new();
    for tab in tabs {
        for state in [
            PanelGoldenState::Empty,
            PanelGoldenState::Populated,
            PanelGoldenState::Error,
        ] {
            expected.push((tab, state));
        }
    }
    assert_eq!(REGISTERED_PANEL_GOLDEN_CASES, expected.as_slice());
}

#[test]
fn panel_help_populated_golden_keeps_a_nonzero_scroll_position() {
    use crate::panel::{PanelTab, PanelUi, Section};
    use std::sync::Arc;

    let model = panel_model();
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 44,
        rows: 24,
    };
    let render = |scroll| {
        let ui = PanelUi {
            tab: PanelTab::Help,
            open: Section::Help,
            width: crate::layout::PanelWidth::Full,
            scroll,
            help: crate::panel::HelpPanelState {
                reg: Some(Arc::new(crate::help::pages::registry_logged(
                    &thegn_core::config::Config::default(),
                ))),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut surface = Surface::new(rect.cols, rect.rows);
        draw_panel(&mut surface, rect, &model, &ui);
        surface.screen_chars_to_string()
    };
    assert_ne!(
        render(0),
        render(2),
        "scroll offset must move the Help body"
    );
}

fn has_bidi_control(text: &str) -> bool {
    text.chars().any(|ch| {
        matches!(
            ch as u32,
            0x061c | 0x200e | 0x200f | 0x202a..=0x202e | 0x2066..=0x2069
        )
    })
}

#[test]
fn draw_text_neutralizes_bidi_controls_before_clipping() {
    let mut s = Surface::new(8, 1);
    draw_text(&mut s, 0, 0, "ab\u{202e}cd", col(S::Text), col(S::Bg1), 4);
    let rendered = lines(&s).remove(0);
    assert_eq!(rendered, "ab\u{FFFD}c    ");
    assert!(!has_bidi_control(&rendered));
}

#[test]
fn draw_text_replaces_controls_like_seg() {
    let mut s = Surface::new(8, 2);
    draw_text(&mut s, 0, 0, "ab\ncd", col(S::Text), col(S::Bg1), 8);
    crate::testkit::frame::assert_frame(&s, "chrome/draw-text-controls.txt");
    let rendered = lines(&s);
    assert!(rendered[0].contains("ab\u{FFFD}cd"), "{rendered:?}");
    assert_eq!(rendered[1], "        ");
}

#[test]
fn draw_text_bold_neutralizes_bidi_controls_before_clipping() {
    let mut s = Surface::new(8, 1);
    draw_text_bold(&mut s, 0, 0, "ab\u{202e}cd", col(S::Text), col(S::Bg1), 4);
    let rendered = lines(&s).remove(0);
    assert_eq!(rendered, "ab\u{FFFD}c    ");
    assert!(!has_bidi_control(&rendered));
}

/// Regression: clipping by raw display width counted a leading combining mark
/// as zero, so the trailing `a` landed in the neighboring cell.
#[test]
fn draw_text_clips_a_leading_combining_mark_by_painted_cells() {
    let mut s = Surface::new(4, 1);
    draw_text(&mut s, 1, 0, "Z", col(S::Text), col(S::Bg1), 1);
    draw_text(&mut s, 0, 0, "\u{0301}a", col(S::Text), col(S::Bg1), 1);
    let cells = s.screen_cells();
    assert_eq!(cells[0][1].str(), "Z", "clipped text overwrote sentinel");
}

/// Regression: the bold primitive shared the same raw-width clip as
/// `draw_text`, letting a leading combining mark push text past its budget.
#[test]
fn draw_text_bold_clips_a_leading_combining_mark_by_painted_cells() {
    let mut s = Surface::new(4, 1);
    draw_text_bold(&mut s, 1, 0, "Z", col(S::Text), col(S::Bg1), 1);
    draw_text_bold(&mut s, 0, 0, "\u{0301}a", col(S::Text), col(S::Bg1), 1);
    let cells = s.screen_cells();
    assert_eq!(
        cells[0][1].str(),
        "Z",
        "clipped bold text overwrote sentinel"
    );
}

#[test]
fn seg_labels_replace_bidi_controls_before_measuring_the_next_label() {
    let mut s = Surface::new(20, 1);
    let line = crate::seg::Line::segs(vec![
        crate::seg::seg(crate::seg::Tok::Slot(S::Text), "feat/\u{2066}evil\u{2069}"),
        crate::seg::seg(crate::seg::Tok::Slot(S::Text), "|"),
        crate::seg::seg(crate::seg::Tok::Slot(S::Text), "next"),
    ]);
    crate::seg::draw_line(&mut s, 0, 0, 20, &line, crate::seg::Tok::Slot(S::Bg1));

    let rendered = lines(&s).remove(0);
    assert_eq!(rendered, "feat/\u{FFFD}evil\u{FFFD}|next    ");
    assert!(!has_bidi_control(&rendered));
}

#[test]
fn config_banner_persists_over_transient_status_until_cleared() {
    let mut model = FrameModel {
        config_banner: Some("CONFIG RELOAD FAILED (showing gen 1, launches refused): x".into()),
        status: "Config reloaded".into(),
        ..Default::default()
    };
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 80,
        rows: 1,
    };
    let mut surface = Surface::new(rect.cols, rect.rows);
    draw_statusbar(&mut surface, rect, &model);
    let text = surface.screen_chars_to_string();
    assert!(text.contains("CONFIG RELOAD FAILED"), "{text:?}");
    assert!(!text.contains("Config reloaded"), "{text:?}");
    model.config_banner = None;
    let mut cleared = Surface::new(rect.cols, rect.rows);
    draw_statusbar(&mut cleared, rect, &model);
    assert!(
        !cleared
            .screen_chars_to_string()
            .contains("CONFIG RELOAD FAILED")
    );
}

#[test]
fn schema_refusal_banner_owns_statusbar_until_compatible_hydration() {
    let mut model = FrameModel {
        state_db: StateDbAvailability::SchemaRefused {
            observed: 72,
            build: 67,
        },
        status: "transient notification that must not hide refusal".into(),
        ..Default::default()
    };
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 80,
        rows: 1,
    };
    let mut surface = Surface::new(rect.cols, rect.rows);
    draw_statusbar(&mut surface, rect, &model);
    let text = surface.screen_chars_to_string();
    assert!(text.contains("disk v72 > build v67"), "{text:?}");
    assert!(text.contains("rebuild/reinstall"), "{text:?}");
    assert!(text.contains("restart host/daemon"), "{text:?}");
    assert!(!text.contains("transient notification"), "{text:?}");

    model.state_db = StateDbAvailability::Available;
    let mut recovered = Surface::new(rect.cols, rect.rows);
    draw_statusbar(&mut recovered, rect, &model);
    assert!(
        !recovered.screen_chars_to_string().contains("DB REFUSED"),
        "successful compatible hydration clears the banner"
    );
}

/// A persistent banner replaces both statusbar clusters, so neither cluster's
/// hit spans may survive it: a click on the banner text used to open the detail
/// of an unpainted item (or the help overlay behind the unpainted `?` chip).
#[test]
fn statusbar_banner_leaves_no_clickable_item_spans() {
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 120,
        rows: 1,
    };
    let mut model = FrameModel {
        key_locked: true,
        ..Default::default()
    };
    model.bars.bottom_left = vec![crate::statusbar_left::HELP_ID.to_string()];
    assert!(!statusbar_banner_shown(&model));
    assert!(!statusbar_item_spans(&model, rect).is_empty());
    assert!(!crate::statusbar_left::left_item_spans(&model, rect).is_empty());

    model.config_banner = Some("CONFIG RELOAD FAILED (showing gen 1, launches refused): x".into());
    assert!(statusbar_banner_shown(&model));
    assert!(statusbar_item_spans(&model, rect).is_empty());
    assert!(crate::statusbar_left::left_item_spans(&model, rect).is_empty());

    model.config_banner = None;
    model.state_db = StateDbAvailability::SchemaRefused {
        observed: 72,
        build: 67,
    };
    assert!(statusbar_banner_shown(&model));
    assert!(statusbar_item_spans(&model, rect).is_empty());
    assert!(crate::statusbar_left::left_item_spans(&model, rect).is_empty());

    model.state_db = StateDbAvailability::OldDaemonRunning;
    assert!(statusbar_item_spans(&model, rect).is_empty());
}

/// Build a minimal sidebar row for renderer tests.
fn row(kind: crate::sidebar::RowKind, label: &str) -> crate::sidebar::SidebarRow {
    crate::sidebar::SidebarRow {
        folder_gone: false,
        pin_key: label.into(),
        ..crate::sidebar::SidebarRow::base(
            kind,
            (kind != crate::sidebar::RowKind::Workspace) as u8,
            label,
            "app",
        )
    }
}

/// Compact committed golden for the sidebar's layout pass. The renderer tests
/// below pair these placements with draw_sidebar output so geometry and paint
/// remain covered by the same frame fixture.
fn sidebar_frame_golden(model: &FrameModel, rect: Rect, scroll: usize) -> String {
    let frame = build_sidebar(model, rect, scroll);
    let visible: Vec<_> = model
        .sidebar_rows
        .iter()
        .filter(|row| row.visible)
        .collect();
    frame
        .rows
        .iter()
        .map(|placement| {
            let row = visible[placement.visible_index];
            format!(
                "{}@{}+{}{} {}",
                placement.visible_index,
                placement.y,
                placement.height,
                if placement.cursor_bar { "*" } else { "" },
                row.label
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn sidebar_paint_golden(model: &FrameModel, rect: Rect) -> String {
    let mut surface = Surface::new(rect.cols, rect.rows);
    draw_sidebar(&mut surface, rect, model);
    surface.screen_chars_to_string()
}

#[test]
fn sidebar_frame_empty() {
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 20,
        rows: 4,
    };
    let model = FrameModel::default();
    assert_eq!(sidebar_frame_golden(&model, rect, 0), "");
    crate::caps::test_override::with_unicode(thegn_core::termcaps::UnicodeLevel::Ascii, || {
        assert_eq!(
            sidebar_paint_golden(&model, rect),
            concat!(
                " WORKSPACES  manual \n",
                "                    \n                    \n                    \n"
            )
        );
        let one_repo = FrameModel {
            sidebar_rows: vec![row(crate::sidebar::RowKind::Workspace, "alpha")],
            ..Default::default()
        };
        assert_eq!(
            sidebar_paint_golden(&one_repo, rect),
            concat!(
                " WORKSPACES  manual \n",
                "                    \n|   v * alpha       \n                    \n"
            )
        );
    });
}

#[test]
fn sidebar_folders_collapsed() {
    use crate::sidebar::RowKind;
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 28,
        rows: 8,
    };
    let session = crate::session::Session::default();
    let workspaces = vec![(
        "alpha".into(),
        "alpha".into(),
        "repo".into(),
        "/repos/alpha".into(),
    )];
    let db_worktrees = ["home", "feature", "later", "pinned"]
        .into_iter()
        .map(|branch| crate::sidebar::DbWorktree {
            slug: "alpha".into(),
            branch: branch.into(),
            repo_path: "/repos/alpha".into(),
            tab_name: format!("alpha/{branch}"),
            path: format!("/wt/{branch}"),
            folder_id: (branch == "feature").then_some(1),
            sandbox_backend: None,
            env_name: None,
            sandbox_profile: None,
            env_degraded: false,
            external: false,
            folder_gone: false,
        })
        .collect::<Vec<_>>();
    let folders = vec![thegn_core::models::FolderRow {
        folder_id: 1,
        repo_path: "/repos/alpha".into(),
        name: "Backend".into(),
        position: 0,
        created_at: 0,
    }];
    let mut view = crate::sidebar::ViewState {
        pins: vec!["alpha/pinned".into()],
        ..Default::default()
    };
    let expanded_rows = crate::sidebar::build_rows(
        &session,
        &workspaces,
        &view,
        &crate::sidebar::SidebarStatus::default(),
        &db_worktrees,
        &folders,
        &[],
    );
    let expanded_model = FrameModel {
        sidebar_rows: expanded_rows,
        ..Default::default()
    };
    let feature_index = expanded_model
        .sidebar_rows
        .iter()
        .position(|r| r.label == "feature")
        .unwrap();
    let folder_index = expanded_model
        .sidebar_rows
        .iter()
        .position(|r| r.kind == RowKind::Folder)
        .unwrap();
    assert!(
        feature_index > folder_index,
        "filed child remains under its folder"
    );
    let pinned_index = expanded_model
        .sidebar_rows
        .iter()
        .position(|r| r.label == "pinned")
        .unwrap();
    let later_index = expanded_model
        .sidebar_rows
        .iter()
        .position(|r| r.label == "later")
        .unwrap();
    assert!(
        pinned_index < later_index,
        "view pins reorder later siblings: {:?}",
        expanded_model
            .sidebar_rows
            .iter()
            .map(|r| &r.label)
            .collect::<Vec<_>>()
    );
    assert_eq!(
        sidebar_frame_golden(&expanded_model, rect, 0),
        "0@2+1* alpha\n1@3+1 pinned\n2@4+1 home\n3@5+1 later\n4@6+1 Backend\n5@7+1 feature"
    );

    view.collapsed.insert("alpha/folder:1".into());
    let collapsed_rows = crate::sidebar::build_rows(
        &session,
        &workspaces,
        &view,
        &crate::sidebar::SidebarStatus::default(),
        &db_worktrees,
        &folders,
        &[],
    );
    let model = FrameModel {
        sidebar_rows: collapsed_rows,
        ..Default::default()
    };
    assert_eq!(
        sidebar_frame_golden(&model, rect, 0),
        // Collapsing the folder frees a row for the always-shown TERMINALS banner.
        "0@2+1* alpha\n1@3+1 pinned\n2@4+1 home\n3@5+1 later\n4@6+1 Backend\n5@7+1 TERMINALS"
    );
    crate::caps::test_override::with_unicode(thegn_core::termcaps::UnicodeLevel::Ascii, || {
        let painted = sidebar_paint_golden(&model, rect);
        assert!(painted.contains("Backend"));
        assert!(
            painted.contains("home") && painted.contains("pinned") && painted.contains("later")
        );
        assert!(
            !painted.contains("feature"),
            "collapsed folder hides its child: {painted:?}"
        );
        assert!(
            painted.lines().nth(2).unwrap().starts_with("|"),
            "selection bar: {painted:?}"
        );
    });
}

#[test]
fn sidebar_selection_scrolled_into_view() {
    let rect = overflow_rect();
    let model = FrameModel {
        sidebar_rows: many_rows(12),
        sidebar_selected: 12,
        sidebar_focused: true,
        ..Default::default()
    };
    let geom = crate::sidebar_view::sidebar_geom(&model, rect);
    let scroll = scroll_to_reveal(&geom.heights, geom.cursor, geom.list_rows, 0);
    assert_eq!(
        sidebar_frame_golden(&model, rect, scroll),
        "9@2+1 wt8\n10@3+1 wt9\n11@4+1 wt10\n12@5+1* wt11"
    );

    let mut painted_model = model.clone();
    painted_model.sidebar_scroll = scroll;
    let painted = sidebar_paint_golden(&painted_model, rect);
    let selected_row = painted.lines().nth(5).unwrap();
    assert!(
        selected_row.starts_with("▐   └   wt11"),
        "scrolled selection marker and row: {painted:?}"
    );
}

#[test]
fn sidebar_remote_badge() {
    use crate::sidebar::{ActivityState, RowKind};
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 40,
        rows: 7,
    };
    let mut remote = row(RowKind::Worktree, "remote-task");
    remote.env_name = Some("build-host-1".into());
    remote.sandbox_backend = Some("ssh".into());
    remote.activity = ActivityState::Active;
    let model = FrameModel {
        sidebar_rows: vec![row(RowKind::Workspace, "repo"), remote],
        sidebar_selected: 1,
        sidebar_focused: true,
        ..Default::default()
    };
    crate::caps::test_override::with_unicode(thegn_core::termcaps::UnicodeLevel::Ascii, || {
        let painted = sidebar_paint_golden(&model, rect);
        assert_eq!(
            painted.lines().nth(3).unwrap(),
            "|   + * remote-task                     "
        );
        let badge_line = painted.lines().nth(4).unwrap();
        assert!(
            badge_line.contains("<build-host-1>"),
            "environment badge delimiters on the selected worktree's detail row: {painted:?}"
        );
        assert!(
            badge_line.contains("(ssh)"),
            "remote backend badge delimiters on the selected worktree's detail row: {painted:?}"
        );
        let row = painted.lines().nth(3).unwrap();
        assert!(
            row.starts_with('|'),
            "selected row bar is painted: {painted:?}"
        );
        assert!(
            row.contains("* remote-task"),
            "activity dot on worktree row: {painted:?}"
        );
    });
}

#[test]
fn sidebar_truncates_wide_glyph_names_without_splitting_cells() {
    use crate::sidebar::RowKind;
    let label = "界界界界界界界界";
    for width in [20, 28, 40] {
        let rect = Rect {
            x: 0,
            y: 0,
            cols: width,
            rows: 5,
        };
        let model = FrameModel {
            sidebar_rows: vec![row(RowKind::Workspace, label)],
            ..Default::default()
        };
        crate::caps::test_override::with_unicode(thegn_core::termcaps::UnicodeLevel::Full, || {
            let painted = sidebar_paint_golden(&model, rect);
            let name_row = painted.lines().nth(2).unwrap();
            let expected_row = match width {
                20 => "▐   ▾ ◆ 界界界界界… ",
                28 => "▐   ▾ ◆ 界界界界界界界界    ",
                40 => "▐   ▾ ◆ 界界界界界界界界                ",
                _ => unreachable!(),
            };
            assert!(
                name_row == expected_row,
                "expected exact glyph prefix and padding at {width}: {name_row:?}"
            );
            assert!(
                !name_row.contains('\u{fffd}'),
                "no split glyph at width {width}: {name_row:?}"
            );
            assert_eq!(unicode_width::UnicodeWidthStr::width(name_row), width);
            assert!(
                painted
                    .lines()
                    .all(|line| unicode_width::UnicodeWidthStr::width(line) == width),
                "paint stays inside {width} cells: {painted:?}"
            );
        });
    }
}

#[test]
fn redraw_pane_card_restores_a_nibbled_border() {
    use crate::center::CenterTree;
    let tree = CenterTree::single(1);
    let area = Rect {
        x: 0,
        y: 0,
        cols: 20,
        rows: 5,
    };
    let frames = tree.layout_framed(area);
    let (_, _frame, content) = frames[0];
    let right = area.x + area.cols - 1;
    let model = FrameModel {
        center_focused: true,
        ..Default::default()
    };
    let mut s = Surface::new(20, 5);
    redraw_pane_card(&mut s, &frames, 1, 1, &model, &|_| String::new());
    assert_eq!(
        s.screen_cells()[2][right].str(),
        "\u{2502}",
        "card border drawn"
    );
    // Simulate content overflowing into the border: a wide glyph straddling
    // the last content column and the border column.
    s.add_change(Change::CursorPosition {
        x: Position::Absolute(content.x + content.cols - 1),
        y: Position::Absolute(2),
    });
    s.add_change(Change::Text("\u{6f22}".into()));
    assert_ne!(
        s.screen_cells()[2][right].str(),
        "\u{2502}",
        "the wide glyph nibbled the border (the bug)"
    );
    // Repainting the card heals every interior border row.
    redraw_pane_card(&mut s, &frames, 1, 1, &model, &|_| String::new());
    for y in (area.y + 1)..(area.y + area.rows - 1) {
        assert_eq!(
            s.screen_cells()[y][right].str(),
            "\u{2502}",
            "border solid again at row {y}"
        );
    }
}

#[test]
fn redraw_pane_card_skips_panes_without_a_card() {
    use crate::center::CenterTree;
    let frames = CenterTree::single(1).layout_framed(Rect {
        x: 0,
        y: 0,
        cols: 20,
        rows: 5,
    });
    let mut s = Surface::new(20, 5);
    // A pane id not in `frames` (e.g. the drawer) is a no-op: nothing drawn.
    redraw_pane_card(&mut s, &frames, 99, 99, &FrameModel::default(), &|_| {
        String::new()
    });
    assert!(
        s.screen_chars_to_string().trim().is_empty(),
        "no card drawn for an absent pane"
    );
}

#[test]
fn sidebar_selection_bar_persists_dimmed_when_unfocused() {
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 24,
        rows: 6,
    };
    use crate::sidebar::RowKind;
    let model = FrameModel {
        sidebar_rows: vec![
            row(RowKind::Workspace, "app"),
            row(RowKind::Worktree, "home"),
        ],
        sidebar_selected: 1,
        sidebar_focused: true,
        ..Default::default()
    };
    // The cursor row sits at list_y (header + blank gap) + workspace row.
    let bar_y = rect.y + 2 + 1;
    let mut s = Surface::new(24, 6);
    draw_sidebar(&mut s, rect, &model);
    assert!(
        s.screen_chars_to_string().contains('\u{2590}'),
        "focused cursor bar present"
    );
    let focused_fg = s.screen_cells()[bar_y][0].attrs().foreground();

    // Unfocused: the bar persists so the selection stays visible...
    let mut unfocused = model.clone();
    unfocused.sidebar_focused = false;
    let mut s2 = Surface::new(24, 6);
    draw_sidebar(&mut s2, rect, &unfocused);
    assert!(
        s2.screen_chars_to_string().contains('\u{2590}'),
        "cursor bar persists when unfocused"
    );
    // ...but dims to a distinct tone so focus is still legible.
    let unfocused_fg = s2.screen_cells()[bar_y][0].attrs().foreground();
    assert_ne!(
        focused_fg, unfocused_fg,
        "unfocused bar dims to a different color"
    );
}

#[test]
fn sidebar_selection_bar_spans_expanded_detail_line() {
    use crate::sidebar::RowKind;
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 24,
        rows: 8,
    };
    // A worktree with disk metadata expands the cursor row to two lines.
    let mut wt = row(RowKind::Worktree, "home");
    wt.disk_bytes = Some(1024);
    let model = FrameModel {
        sidebar_rows: vec![row(RowKind::Workspace, "app"), wt],
        sidebar_selected: 1,
        sidebar_focused: true,
        ..Default::default()
    };
    let frame = build_sidebar(&model, rect, model.sidebar_scroll);
    let cursor = frame.rows.iter().find(|p| p.visible_index == 1).unwrap();
    assert_eq!(cursor.height, 2, "detail line expands the cursor row");

    let mut s = Surface::new(24, 8);
    draw_sidebar(&mut s, rect, &model);
    let cells = s.screen_cells();
    // The bar paints col 0 of both rows of the placement.
    assert_eq!(cells[cursor.y][0].str(), "\u{2590}", "bar on name line");
    assert_eq!(
        cells[cursor.y + 1][0].str(),
        "\u{2590}",
        "bar on detail line"
    );
}

#[test]
fn statusbar_items_includes_badges_so_they_are_navigable() {
    // The core fix: badges (notifications/agent/…) must be in the same
    // ordered item list nav steps, after the config widgets — otherwise the
    // cursor can never reach them (the original bug).
    let model = FrameModel {
        bars: thegn_core::config::BarsConfig {
            bottom_right: vec!["loc".into()],
            ..Default::default()
        },
        loc: Some(thegn_core::loc::LocReport::total_only(1234)),
        panel: crate::panel::PanelData {
            notifications: vec![thegn_core::notification::Notification {
                id: 1,
                kind: thegn_core::notification::NotificationKind::AgentFailed,
                source_ref: "wt".into(),
                message: "boom".into(),
                created_at_ms: thegn_core::util::now(),
                read: false,
                worktree_path: String::new(),
            }],
            ..Default::default()
        },
        zoomed: true,
        ..Default::default()
    };
    let ids: Vec<BarItemId> = statusbar_items(&model)
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(ids[0], BarItemId::Widget("loc".into()), "widgets first");
    // An unread alert row surfaces on the ONE attention chip (there is no
    // separate inbox-flag chip any more).
    assert!(ids.contains(&BarItemId::Badge(BarBadge::Attention)));
    assert!(!ids.contains(&BarItemId::Badge(BarBadge::Notifications)));
    assert!(ids.contains(&BarItemId::Badge(BarBadge::Zoom)));
}

#[test]
fn statusbar_notify_chip_reflects_dnd_and_mode() {
    // No DND, no mode ⇒ no notify chip.
    let plain = FrameModel::default();
    let text = |m: &FrameModel| -> String {
        statusbar_items(m)
            .into_iter()
            .flat_map(|(_, segs)| segs)
            .map(|s| s.text)
            .collect()
    };
    assert!(!text(&plain).contains("dnd"));

    // Active mode ⇒ a mode chip.
    let moded = FrameModel {
        notify_mode: "focus".into(),
        ..Default::default()
    };
    assert!(text(&moded).contains("focus"));

    // DND wins and shows the mode alongside it.
    let dnd = FrameModel {
        notify_dnd: true,
        notify_mode: "focus".into(),
        ..Default::default()
    };
    let t = text(&dnd);
    assert!(t.contains("dnd"));
    assert!(t.contains("focus"));
}

#[test]
fn masthead_fit_sheds_items_when_narrow() {
    // Navigation enumerates exactly what draw shows, so the width-degraded
    // drop must shrink the navigable set too (no cursor on a hidden item).
    let model = FrameModel {
        bars: thegn_core::config::BarsConfig {
            top_right: vec!["cpu".into(), "mem".into(), "swap".into(), "date".into()],
            ..Default::default()
        },
        stats: thegn_metrics::StatsSnapshot {
            cpu_pct: Some(99),
            mem_gib: Some((4.0, 16.0)),
            swap_gib: Some((1.0, 8.0)),
            ..Default::default()
        },
        ..Default::default()
    };
    let wide = crate::masthead::masthead_layout(&model, 200, None).right_spans;
    let narrow = crate::masthead::masthead_layout(&model, 24, None).right_spans;
    assert_eq!(wide.len(), 4);
    assert!(
        narrow.len() < wide.len(),
        "narrow={} wide={}",
        narrow.len(),
        wide.len()
    );
    // cpu/mem survive longest (softest stats shed first).
    assert!(
        narrow
            .iter()
            .any(|(id, _, _)| *id == BarItemId::Widget("cpu".into()))
    );
}

#[test]
fn masthead_left_keeps_active_chip_and_never_overlaps_when_narrow() {
    // The top bar degrades like the bottom bar: the active app-tab chip stays,
    // the breadcrumb elides with `…`, and the right stats cluster never runs
    // into the left content (no overlap, nothing clipped mid-glyph).
    let model = FrameModel {
        bars: thegn_core::config::BarsConfig {
            top_left: vec!["brand".into(), "clock".into()],
            top_right: vec!["cpu".into(), "mem".into(), "date".into()],
            ..Default::default()
        },
        app_tabs: vec!["work".into(), "chat".into(), "observe".into()],
        active_app: 1,
        stats: thegn_metrics::StatsSnapshot {
            cpu_pct: Some(50),
            mem_gib: Some((4.0, 16.0)),
            ..Default::default()
        },
        ..Default::default()
    };
    for cols in [40usize, 60, 96, 160] {
        let lay = crate::masthead::masthead_layout(&model, cols, None);
        // The active chip ("chat") is always present.
        let left_text: String = lay.left.iter().map(|s| s.text.as_str()).collect();
        assert!(
            left_text.contains("chat"),
            "active chip missing at cols={cols}: {left_text:?}"
        );
        // Left + right + the split gutter fit within the width — no overlap.
        let lw = crate::seg::seg_width(&lay.left);
        let rw = crate::seg::seg_width(&lay.right);
        assert!(
            lw + rw + usize::from(rw > 0) <= cols,
            "overlap at cols={cols}: left={lw} right={rw}"
        );
    }
}

#[test]
fn masthead_item_spans_match_painted_right_cluster() {
    // Hit-test Rects must land exactly on the painted stat cells: the cluster is
    // right-aligned, so the first span sits at cols - right_width.
    let model = FrameModel {
        bars: thegn_core::config::BarsConfig {
            top_right: vec!["cpu".into(), "mem".into()],
            ..Default::default()
        },
        stats: thegn_metrics::StatsSnapshot {
            cpu_pct: Some(50),
            mem_gib: Some((4.0, 16.0)),
            ..Default::default()
        },
        ..Default::default()
    };
    let chrome = layout::compute(160, 10, false, false);
    let spans = crate::masthead::masthead_item_spans(&model, &chrome);
    assert_eq!(spans.len(), 2);
    // Spans are in display order and don't overlap.
    assert!(spans[0].1.x + spans[0].1.cols <= spans[1].1.x);
    // The cluster hugs the right edge (within the 1-col trailing margin).
    let cols = chrome.masthead.cols;
    let last = &spans[1].1;
    assert!(last.x + last.cols <= cols);
    assert!(last.x + last.cols >= cols - 2);
}

/// The painted cells of the masthead row covered by `r`, as a string.
fn masthead_cells(s: &Surface, r: Rect) -> String {
    lines(s)[r.y].chars().skip(r.x).take(r.cols).collect()
}

fn chip_model(tabs: &[&str], active: usize) -> FrameModel {
    FrameModel {
        app_tabs: tabs.iter().map(|t| (*t).to_string()).collect(),
        active_app: active,
        ..Default::default()
    }
}

#[test]
fn masthead_chip_spans_match_painted_chips() {
    let model = chip_model(&["work", "chat", "notes"], 1);
    let chrome = layout::compute(160, 10, false, false);
    let mut s = Surface::new(160, 10);
    draw_masthead(&mut s, &chrome, &model);
    let spans = crate::masthead::masthead_chip_spans(&model, &chrome);
    assert_eq!(
        spans.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
        vec![0, 1, 2],
        "every chip fits at 160 cols, in tab order"
    );
    for (idx, r) in &spans {
        assert_eq!(r.rows, 1);
        assert_eq!(r.y, chrome.masthead_stats_row().y);
        assert_eq!(
            masthead_cells(&s, *r),
            format!(" {} ", model.app_tabs[*idx]),
            "span {idx} covers exactly its painted pill"
        );
    }
    // Spans are disjoint and separated by the one-cell gap.
    for w in spans.windows(2) {
        assert_eq!(w[0].1.x + w[0].1.cols + 1, w[1].1.x);
    }
    // Inactive chips sit on the faint quiet pill (a button, not bare text);
    // the active chip keeps its focus pill.
    let dim = with_palette(|p| slot_rgb(p, S::Dim).to_string());
    let quiet = theme_color(&theme::blend_over(&dim, &panel_rgb(), 0.10));
    let focus = theme_color(&theme::blend_over(&focus_rgb(), &panel_rgb(), 0.28));
    let cells = s.screen_cells();
    let row = &cells[spans[0].1.y];
    for (idx, r) in &spans {
        let want = if *idx == model.active_app {
            focus
        } else {
            quiet
        };
        for (x, cell) in row.iter().enumerate().skip(r.x).take(r.cols) {
            assert_eq!(
                cell.attrs().background(),
                want,
                "chip {idx} background at x={x}"
            );
        }
    }
}

#[test]
fn masthead_narrow_width_drops_inactive_chip_spans_but_keeps_active() {
    let tabs = [
        "work",
        "chat",
        "alpha-long-app-name",
        "bravo-long-app-name",
        "charlie-long-app-name",
    ];
    let model = chip_model(&tabs, 3);
    let mut dropped_any = false;
    for cols in [40usize, 60, 72, 96] {
        let chrome = layout::compute(cols, 10, false, false);
        let mut s = Surface::new(cols, 10);
        draw_masthead(&mut s, &chrome, &model);
        let spans = crate::masthead::masthead_chip_spans(&model, &chrome);
        assert!(
            spans.iter().any(|(i, _)| *i == 3),
            "active chip always has a span at cols={cols}: {spans:?}"
        );
        for (idx, r) in &spans {
            assert!(r.x + r.cols <= cols, "span inside the row at cols={cols}");
            assert_eq!(masthead_cells(&s, *r), format!(" {} ", tabs[*idx]));
        }
        let row = &lines(&s)[0];
        for (idx, tab) in tabs.iter().enumerate() {
            if !spans.iter().any(|(i, _)| *i == idx) {
                dropped_any = true;
                assert!(
                    !row.contains(&format!(" {tab} ")),
                    "a dropped chip is not painted at cols={cols}: {row:?}"
                );
            }
        }
    }
    assert!(dropped_any, "some width must drop an inactive chip");
}

#[test]
fn chip_at_hits_misses_and_edges() {
    let r = |x, cols| Rect {
        x,
        y: 0,
        cols,
        rows: 1,
    };
    let spans = [(0usize, r(2, 4)), (2usize, r(7, 3))];
    assert_eq!(
        crate::masthead::chip_at(&spans, 1, 0),
        None,
        "left of the first chip"
    );
    assert_eq!(
        crate::masthead::chip_at(&spans, 2, 0),
        Some(0),
        "first cell"
    );
    assert_eq!(crate::masthead::chip_at(&spans, 5, 0), Some(0), "last cell");
    assert_eq!(
        crate::masthead::chip_at(&spans, 6, 0),
        None,
        "the gap between chips"
    );
    assert_eq!(
        crate::masthead::chip_at(&spans, 7, 0),
        Some(2),
        "second chip's first cell"
    );
    assert_eq!(crate::masthead::chip_at(&spans, 9, 0), Some(2));
    assert_eq!(
        crate::masthead::chip_at(&spans, 10, 0),
        None,
        "one past the last chip"
    );
    assert_eq!(crate::masthead::chip_at(&spans, 3, 1), None, "wrong row");
    assert_eq!(crate::masthead::chip_at(&[], 3, 0), None);
}

#[test]
fn masthead_chip_hit_round_trips_through_chip_at() {
    let model = chip_model(&["work", "chat", "notes"], 0);
    let chrome = layout::compute(160, 10, false, false);
    let spans = crate::masthead::masthead_chip_spans(&model, &chrome);
    for (idx, r) in &spans {
        assert_eq!(crate::masthead::chip_at(&spans, r.x, r.y), Some(*idx));
        assert_eq!(
            crate::masthead::chip_at(&spans, r.x + r.cols - 1, r.y),
            Some(*idx)
        );
    }
}

/// THE-2480: the separator grab bands are column-only tests, and the sidebar's
/// width puts its separator under the Work/Observe chips — the press armed a
/// resize and swallowed the click. Through the real press decision, a chip cell
/// that coincides with the separator column must never grab, while the same
/// column on a sidebar row still does.
#[test]
fn masthead_chip_cells_never_arm_a_separator_grab_at_any_width() {
    use crate::drag_hit::{SepSide, grabs_separator};
    let model = chip_model(&["work", "Observe"], 0);
    let mut collisions = 0;
    for sidebar_cols in 1..=80usize {
        let chrome = layout::compute_with_width(160, 30, true, false, sidebar_cols);
        let (Some(sep), Some(sb)) = (chrome.sep_left, chrome.sidebar) else {
            continue;
        };
        let band = Some((sb.y, sb.rows));
        let spans = crate::masthead::masthead_chip_spans(&model, &chrome);
        for (idx, r) in &spans {
            for x in r.x..r.x + r.cols {
                assert_eq!(crate::masthead::chip_at(&spans, x, r.y), Some(*idx));
                assert!(
                    !grabs_separator(Some(sep), SepSide::Sidebar, band, x, r.y),
                    "chip {idx} cell x={x} grabbable at sidebar_cols={sidebar_cols}"
                );
                if x == sep || x == sep + 1 {
                    collisions += 1;
                    // The same column, one row inside the sidebar band, grabs.
                    assert!(grabs_separator(Some(sep), SepSide::Sidebar, band, x, sb.y));
                }
            }
        }
    }
    assert!(collisions > 0, "no width put the separator under a chip");
}

#[test]
fn masthead_sidebar_chip_appears_only_when_hidden() {
    use crate::layout::SidebarMode;
    let chrome = layout::compute(160, 10, false, false);
    for mode in [SidebarMode::Full, SidebarMode::Rail] {
        let model = FrameModel {
            sidebar_mode: mode,
            ..chip_model(&["work", "chat"], 0)
        };
        assert_eq!(
            crate::masthead::masthead_sidebar_chip_span(&model, &chrome),
            None,
            "{mode:?}"
        );
        let mut s = Surface::new(160, 10);
        draw_masthead(&mut s, &chrome, &model);
        assert!(!lines(&s)[0].contains("sidebar hidden"), "{mode:?}");
    }

    let model = FrameModel {
        sidebar_mode: SidebarMode::Hidden,
        ..chip_model(&["work", "chat"], 0)
    };
    let glyph = crate::caps::active_glyphs().sidebar_mode_hidden;
    let mut s = Surface::new(160, 10);
    draw_masthead(&mut s, &chrome, &model);
    let span =
        crate::masthead::masthead_sidebar_chip_span(&model, &chrome).expect("hidden chip span");
    assert_eq!(
        masthead_cells(&s, span),
        format!(" {glyph} sidebar hidden ")
    );
    // It leads the app chips and never overlaps them.
    let chips = crate::masthead::masthead_chip_spans(&model, &chrome);
    assert_eq!(chips.len(), 2);
    assert_eq!(span.x + span.cols + 1, chips[0].1.x);
    assert_eq!(crate::masthead::chip_at(&chips, span.x, span.y), None);

    // Narrow rung: the glyph alone.
    let narrow = layout::compute(70, 10, false, false);
    let mut s = Surface::new(70, 10);
    draw_masthead(&mut s, &narrow, &model);
    let span = crate::masthead::masthead_sidebar_chip_span(&model, &narrow)
        .expect("narrow hidden chip span");
    assert_eq!(masthead_cells(&s, span), format!(" {glyph} "));
    assert!(!lines(&s)[0].contains("sidebar hidden"));
}

#[test]
fn masthead_sidebar_chip_renders_ascii_fallback() {
    crate::caps::test_override::with_unicode(thegn_core::termcaps::UnicodeLevel::Ascii, || {
        let model = FrameModel {
            sidebar_mode: crate::layout::SidebarMode::Hidden,
            ..chip_model(&["work"], 0)
        };
        let chrome = layout::compute(160, 10, false, false);
        let mut s = Surface::new(160, 10);
        draw_masthead(&mut s, &chrome, &model);
        let span =
            crate::masthead::masthead_sidebar_chip_span(&model, &chrome).expect("hidden chip span");
        assert_eq!(masthead_cells(&s, span), " . sidebar hidden ");
    });
}

#[test]
fn workspace_slot_digits_skip_unswitchable_and_count_in_order() {
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 24,
        rows: 10,
    };
    use crate::sidebar::RowKind;
    // a: switchable → slot 1. b: live-fallback (no path) → no slot.
    // c: switchable → slot 2 (the counter skips b, matching
    // sidebar_workspace_order's filter_map).
    let mut a = row(RowKind::Workspace, "alpha");
    a.worktree_path = Some("/repo/alpha".into());
    let b = row(RowKind::Workspace, "bravo"); // worktree_path: None
    let mut c = row(RowKind::Workspace, "charlie");
    c.worktree_path = Some("/repo/charlie".into());
    let model = FrameModel {
        sidebar_rows: vec![a, b, c],
        // Digits are revealed only while the sidebar is focused.
        sidebar_focused: true,
        ..Default::default()
    };
    let mut s = Surface::new(24, 10);
    draw_sidebar(&mut s, rect, &model);
    let text = s.screen_chars_to_string();
    assert!(
        text.contains("1 \u{25be} \u{25c6} alpha"),
        "alpha is slot 1: {text:?}"
    );
    // bravo gets no digit (unswitchable) — only its bare caret + label.
    assert!(
        text.contains("\u{25be} \u{25c6} bravo"),
        "bravo present: {text:?}"
    );
    assert!(
        !text.contains("2 \u{25be} \u{25c6} bravo") && !text.contains("1 \u{25be} \u{25c6} bravo"),
        "bravo has no slot digit: {text:?}"
    );
    assert!(
        text.contains("2 \u{25be} \u{25c6} charlie"),
        "charlie is slot 2 (bravo skipped): {text:?}"
    );
}

#[test]
fn quick_jump_digits_revealed_only_while_sidebar_focused() {
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 24,
        rows: 6,
    };
    use crate::sidebar::{RowKind, RowTarget};
    // A switchable workspace carries a `worktree_path`; a worktree with a
    // Tab target gets an Alt+N jump digit.
    let mut ws = row(RowKind::Workspace, "app");
    ws.worktree_path = Some("/repo/app".into());
    let mut wt = row(RowKind::Worktree, "home");
    wt.tab_target = Some(RowTarget::Tab(0, 0));
    let model = FrameModel {
        sidebar_rows: vec![ws, wt],
        sidebar_selected: 0,
        sidebar_focused: true,
        ..Default::default()
    };
    let mut s = Surface::new(24, 6);
    draw_sidebar(&mut s, rect, &model);
    let focused = s.screen_chars_to_string();
    // Focused: workspace shows its Ctrl+N digit, worktree its Alt+N digit.
    assert!(
        focused.contains("1 \u{25be} \u{25c6} app"),
        "workspace digit while focused: {focused:?}"
    );
    assert!(
        focused.contains("1 "),
        "worktree digit while focused: {focused:?}"
    );

    // Unfocused: the resting view is decluttered — no digits at all.
    let mut unfocused = model.clone();
    unfocused.sidebar_focused = false;
    let mut s2 = Surface::new(24, 6);
    draw_sidebar(&mut s2, rect, &unfocused);
    let text2 = s2.screen_chars_to_string();
    assert!(
        text2.contains("\u{25be} \u{25c6} app") && !text2.contains("1 \u{25be} \u{25c6} app"),
        "no workspace digit when unfocused: {text2:?}"
    );
}

#[test]
fn worktree_rows_show_alt_jump_digits_in_order_when_focused() {
    use crate::sidebar::{RowKind, RowTarget};
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 24,
        rows: 8,
    };
    let mut ws = row(RowKind::Workspace, "app");
    ws.worktree_path = Some("/repo/app".into());
    let mut a = row(RowKind::Worktree, "alpha");
    a.tab_target = Some(RowTarget::Tab(0, 0));
    let mut b = row(RowKind::Worktree, "bravo");
    b.tab_target = Some(RowTarget::Tab(1, 0));
    let model = FrameModel {
        sidebar_rows: vec![ws, a, b],
        // Select the workspace so neither worktree expands (keeps rows 1-line).
        sidebar_selected: 0,
        sidebar_focused: true,
        ..Default::default()
    };
    let mut s = Surface::new(24, 8);
    draw_sidebar(&mut s, rect, &model);
    let text = s.screen_chars_to_string();
    assert!(
        text.contains("1 ") && text.contains("alpha"),
        "alpha is worktree slot 1: {text:?}"
    );
    assert!(
        text.contains("2 ") && text.contains("bravo"),
        "bravo is worktree slot 2: {text:?}"
    );
}

#[test]
fn sidebar_renders_glyphs_caret_and_dirty() {
    use crate::sidebar::{ActivityState, GitGlyphs, RowKind};
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 30,
        rows: 8,
    };
    let mut ws = row(RowKind::Workspace, "app");
    ws.collapsed = false;
    let mut wt = row(RowKind::Worktree, "feat");
    wt.git = Some(GitGlyphs {
        dirty: true,
        ahead: 2,
        behind: 1,
        ..Default::default()
    });
    wt.activity = ActivityState::Active;
    let model = FrameModel {
        sidebar_rows: vec![ws, wt],
        sidebar_selected: 0,
        sidebar_focused: true,
        ..Default::default()
    };
    let mut s = Surface::new(30, 8);
    draw_sidebar(&mut s, rect, &model);
    let text = s.screen_chars_to_string();
    assert!(text.contains('\u{25be}'), "expanded caret ▾: {text:?}"); // expanded workspace
    assert!(text.contains("feat"));
    assert!(text.contains('\u{2191}'), "ahead glyph ↑: {text:?}");
    assert!(text.contains('\u{2193}'), "behind glyph ↓: {text:?}");
}

#[test]
fn sidebar_ascii_caps_render_pure_ascii() {
    // The one test that retires the "glyph missing its fallback" bug class:
    // render a fully-populated sidebar (workspace kinds, folder, worktree with
    // git/alert/activity + the expanded detail line with env/backend/PR/MQ/
    // unread badges, terminal host groups, the banner and its hint) under
    // ASCII caps, and require the entire frame to be 7-bit ASCII.
    use crate::sidebar::{ActivityState, GitGlyphs, RowKind};
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 44,
        rows: 18,
    };
    let mut dir_ws = row(RowKind::Workspace, "notes");
    dir_ws.dir = true;
    let mut wt = row(RowKind::Worktree, "feat");
    wt.git = Some(GitGlyphs {
        dirty: true,
        ahead: 2,
        behind: 1,
        ..Default::default()
    });
    wt.activity = ActivityState::Active;
    wt.alert_count = 3;
    wt.env_name = Some("gpu".into());
    wt.sandbox_backend = Some("podman".into());
    wt.pr_count = Some(1);
    wt.unread_count = 2;
    wt.disk_bytes = Some(4 * 1024 * 1024 * 1024);
    wt.mq_status = Some(thegn_core::attention::MqStatus::NeedsHuman);
    let mut term = row(RowKind::Terminal, "prodbox");
    term.terminal_connection = Some("ssh dave@prod".into());
    let rows = vec![
        row(RowKind::Workspace, "app"),
        dir_ws,
        row(RowKind::Folder, "Backend (2)"),
        wt,
        row(RowKind::SectionHeading, "TERMINALS"),
        row(RowKind::TerminalHost, "prod"),
        term,
        row(RowKind::EmptyHint, "No terminals - Enter to add"),
    ];
    // Cursor on the worktree row so its two-line detail tier renders too.
    let cursor = 3;
    crate::caps::test_override::with_unicode(thegn_core::termcaps::UnicodeLevel::Ascii, || {
        let model = FrameModel {
            sidebar_rows: rows.clone(),
            sidebar_selected: cursor,
            sidebar_focused: true,
            ..Default::default()
        };
        let mut s = Surface::new(rect.cols, rect.rows);
        draw_sidebar(&mut s, rect, &model);
        let text = s.screen_chars_to_string();
        assert!(text.contains("feat"), "sanity: rows rendered: {text:?}");
        for (i, line) in text.lines().enumerate() {
            assert!(
                line.is_ascii(),
                "non-ASCII cell under Ascii caps on line {i}: {line:?}"
            );
        }
        // The rail must degrade too.
        let rail = FrameModel {
            sidebar_rows: rows.clone(),
            sidebar_selected: cursor,
            sidebar_rail: true,
            ..Default::default()
        };
        let mut s = Surface::new(4, rect.rows);
        draw_sidebar(
            &mut s,
            Rect {
                x: 0,
                y: 0,
                cols: 4,
                rows: rect.rows,
            },
            &rail,
        );
        let text = s.screen_chars_to_string();
        for (i, line) in text.lines().enumerate() {
            assert!(line.is_ascii(), "rail non-ASCII on line {i}: {line:?}");
        }
    });
}

fn populated_theme_frame(
    palette: theme::Palette,
    stats_icons: thegn_core::config::StatsConfig,
) -> Surface {
    let cols = 160;
    let rows = 40;
    let chrome = layout::compute(cols, rows, true, true);
    let accent = palette.accent.clone();
    let model = FrameModel {
        worktree: "repo/home".into(),
        tabs: vec!["1".into(), "2".into()],
        active_tab: 0,
        sidebar_rows: vec![
            row(crate::sidebar::RowKind::Workspace, "repo"),
            row(crate::sidebar::RowKind::Worktree, "feat"),
        ],
        panel: crate::panel::PanelData {
            branch: "feat".into(),
            ..Default::default()
        },
        stats: thegn_metrics::StatsSnapshot {
            net_bps: Some((1024, 512)),
            net_medium: thegn_metrics::NetMedium::Wifi,
            ..Default::default()
        },
        bars: thegn_core::config::BarsConfig {
            top_right: vec!["net".into()],
            ..Default::default()
        },
        stats_icons,
        accent,
        status: "ready".into(),
        ..Default::default()
    };
    let mut surface = Surface::new(cols, rows);
    crate::chrome::with_test_palette(palette, || {
        draw_chrome(
            &mut surface,
            &chrome,
            &model,
            &crate::panel::PanelUi::default(),
        );
    });
    surface
}

fn assert_rendered_pair_meets(surface: &mut Surface, fg: &str, bg: &str, floor: f32) {
    let expected_fg = theme_color(fg);
    let expected_bg = theme_color(bg);
    let present = surface.screen_cells().into_iter().flatten().any(|cell| {
        cell.attrs().foreground() == expected_fg && cell.attrs().background() == expected_bg
    });
    assert!(present, "frame did not render {fg} on {bg}");
    let ratio = theme::contrast_ratio(fg, bg);
    assert!(
        ratio >= floor,
        "rendered {fg} on {bg} = {ratio:.2}:1, want >= {floor}:1"
    );
}

#[test]
fn ascii_mode_has_no_private_use_glyphs() {
    let palette = theme::preset("prism").expect("built-in theme");
    let rendered =
        crate::caps::test_override::with_unicode(thegn_core::termcaps::UnicodeLevel::Ascii, || {
            populated_theme_frame(palette, thegn_core::config::StatsConfig::default())
                .screen_chars_to_string()
        });

    assert!(
        rendered.contains("feat"),
        "populated chrome rendered: {rendered:?}"
    );
    assert!(
        !rendered.chars().any(|ch| {
            matches!(
                ch as u32,
                0xE000..=0xF8FF | 0xF0000..=0xFFFFD | 0x100000..=0x10FFFD
            )
        }),
        "ASCII chrome contains a private-use glyph: {rendered:?}"
    );
    assert!(
        rendered.contains("w v") && rendered.contains("1K") && rendered.contains("512B"),
        "ASCII network widget uses its text fallback and shows both rates: {rendered:?}"
    );
}

#[test]
fn every_builtin_theme_renders_a_populated_frame() {
    for name in theme::PRESETS {
        let mut palette = theme::preset(name).expect("listed built-in theme");
        theme::extend_palette(&mut palette);
        let mut frame =
            populated_theme_frame(palette.clone(), thegn_core::config::StatsConfig::default());
        let rendered = frame.screen_chars_to_string();
        assert!(
            rendered.contains("REPO \u{25b8} home")
                && rendered.contains("feat")
                && rendered.contains("ready"),
            "{name} should render populated chrome: {rendered:?}"
        );
        assert!(
            rendered.contains("\u{f1eb} ↓") && rendered.contains("1K") && rendered.contains("512B"),
            "{name} paints the Full network icon and both rates"
        );
        let text_floor = if *name == "prism" { 7.0 } else { 4.5 };
        assert_rendered_pair_meets(&mut frame, &palette.text, &palette.panel, text_floor);
        assert_rendered_pair_meets(&mut frame, &palette.accent, &palette.bg0, 3.0);
    }
}

#[test]
fn basic_unicode_without_nerd_font_uses_plain_text_stats_icons() {
    let mut palette = theme::preset("prism").expect("built-in theme");
    theme::extend_palette(&mut palette);
    let icons = thegn_core::config::StatsConfig {
        net_icon: "NET".into(),
        ..Default::default()
    };
    let rendered =
        crate::caps::test_override::with_unicode(thegn_core::termcaps::UnicodeLevel::Basic, || {
            populated_theme_frame(palette, icons).screen_chars_to_string()
        });
    assert!(
        rendered.contains("NET ↓") && rendered.contains("1K") && rendered.contains("512B"),
        "plain-text network icon and both rates are visible: {rendered:?}"
    );
    assert!(
        !rendered.chars().any(|ch| {
            matches!(
                ch as u32,
                0xE000..=0xF8FF | 0xF0000..=0xFFFFD | 0x100000..=0x10FFFD
            )
        }),
        "Basic UTF-8 frame without Nerd Font icons contains a private-use glyph: {rendered:?}"
    );
}

#[test]
fn light_and_dark_frames_differ_only_in_style() {
    let mut dark = theme::preset("storm").expect("built-in dark theme");
    theme::extend_palette(&mut dark);
    let mut light = theme::preset("light").expect("built-in light theme");
    theme::extend_palette(&mut light);

    let mut dark_frame = populated_theme_frame(dark, thegn_core::config::StatsConfig::default());
    let mut light_frame = populated_theme_frame(light, thegn_core::config::StatsConfig::default());
    assert_eq!(
        dark_frame.screen_chars_to_string(),
        light_frame.screen_chars_to_string(),
        "light and dark frames keep the same glyphs and content"
    );
    assert!(
        dark_frame
            .screen_cells()
            .into_iter()
            .flatten()
            .zip(light_frame.screen_cells().into_iter().flatten())
            .any(|(dark, light)| {
                dark.attrs().foreground() != light.attrs().foreground()
                    || dark.attrs().background() != light.attrs().background()
            }),
        "light and dark palettes change rendered styles"
    );
}

#[test]
fn sidebar_rail_keeps_workspace_and_terminal_identity() {
    // Rail regression: workspaces show a bold initial, terminals show
    // dot+initial like worktrees, and EmptyHint rows render nothing.
    use crate::sidebar::RowKind;
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 4,
        rows: 8,
    };
    let mut term = row(RowKind::Terminal, "zsh-box");
    term.terminal_connection = Some("ssh box".into());
    let model = FrameModel {
        sidebar_rows: vec![
            row(RowKind::Workspace, "app"),
            row(RowKind::Worktree, "feat"),
            row(RowKind::SectionHeading, "TERMINALS"),
            term,
            row(RowKind::EmptyHint, "No terminals"),
        ],
        sidebar_rail: true,
        ..Default::default()
    };
    let mut s = Surface::new(rect.cols, rect.rows);
    draw_sidebar(&mut s, rect, &model);
    let text = s.screen_chars_to_string();
    let lines: Vec<&str> = text.lines().collect();
    // Row 0 is the rail-mode glyph; the rows start one row lower.
    assert!(
        lines[0].contains(crate::caps::active_glyphs().sidebar_mode_rail),
        "rail mode glyph: {lines:?}"
    );
    assert!(lines[1].contains('a'), "workspace initial: {lines:?}");
    assert!(lines[2].contains('f'), "worktree initial: {lines:?}");
    assert!(lines[4].contains('z'), "terminal initial: {lines:?}");
    assert!(
        lines[5].trim().is_empty(),
        "EmptyHint renders nothing in rail: {lines:?}"
    );
}

#[test]
fn sidebar_renders_badges_for_pr_unread_and_alert() {
    use crate::sidebar::RowKind;
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 40,
        rows: 6,
    };
    let mut ws = row(RowKind::Workspace, "app");
    ws.collapsed = false;
    let mut wt = row(RowKind::Worktree, "feat");
    wt.pr_count = Some(2);
    wt.unread_count = 3;
    wt.alert_count = 1;
    let model = FrameModel {
        sidebar_rows: vec![ws, wt],
        // Select the worktree so its two-tier detail line (PR/unread)
        // expands; the alert badge is always-on on the primary line. The detail
        // line only shows while the sidebar owns focus.
        sidebar_selected: 1,
        sidebar_focused: true,
        ..Default::default()
    };
    let mut s = Surface::new(40, 6);
    draw_sidebar(&mut s, rect, &model);
    let text = s.screen_chars_to_string();
    assert!(text.contains('\u{2b21}'), "PR badge glyph ⬡: {text:?}");
    assert!(text.contains('\u{2709}'), "unread badge glyph ✉: {text:?}");
    assert!(text.contains('\u{26a0}'), "alert badge glyph ⚠: {text:?}");
    // Counts render alongside the glyphs.
    assert!(text.contains('2') && text.contains('3') && text.contains('1'));
}

#[test]
fn sidebar_worktree_row_shows_diff_stat_pr_chip_and_focus_detail() {
    use crate::sidebar::{GitGlyphs, RowKind};
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 60,
        rows: 6,
    };
    let mut ws = row(RowKind::Workspace, "app");
    ws.collapsed = false;
    let mut wt = row(RowKind::Worktree, "feat");
    wt.git = Some(GitGlyphs {
        dirty: true,
        ahead: 2,
        behind: 1,
        add: thegn_svc::git::DiffCount::Exact(42),
        del: thegn_svc::git::DiffCount::Exact(7),
        branch_diff: Some((
            thegn_svc::git::DiffCount::Exact(310),
            thegn_svc::git::DiffCount::Exact(84),
        )),
        submodule_dirty: false,
        jj: false,
    });
    wt.pr_number = Some(123);
    let model = FrameModel {
        sidebar_rows: vec![ws, wt],
        sidebar_selected: 1,
        sidebar_focused: true,
        ..Default::default()
    };
    let mut s = Surface::new(rect.cols, rect.rows);
    draw_sidebar(&mut s, rect, &model);
    let text = s.screen_chars_to_string();
    // Uncommitted diff stat (green +adds / red -dels) on the main line.
    assert!(text.contains("+42"), "additions: {text:?}");
    assert!(text.contains("-7"), "deletions: {text:?}");
    // Ahead/behind arrows still render.
    assert!(
        text.contains('\u{2191}') && text.contains('\u{2193}'),
        "arrows: {text:?}"
    );
    // Compact PR chip (⬡123), NOT the old `[PR: …]` name wrap.
    assert!(
        text.contains('\u{2b21}') && text.contains("123"),
        "PR chip: {text:?}"
    );
    assert!(
        !text.contains("[PR:"),
        "PR no longer wraps the name: {text:?}"
    );
    // Focused detail line leads with the branch name + the branch-vs-base stat.
    assert!(text.contains("feat"), "branch on detail line: {text:?}");
    assert!(
        text.contains("+310") && text.contains("-84"),
        "branch stat: {text:?}"
    );
}

#[test]
fn sidebar_worktree_detail_hidden_when_sidebar_unfocused() {
    use crate::sidebar::{GitGlyphs, RowKind};
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 60,
        rows: 6,
    };
    let mut ws = row(RowKind::Workspace, "app");
    ws.collapsed = false;
    let mut wt = row(RowKind::Worktree, "feat");
    wt.git = Some(GitGlyphs {
        branch_diff: Some((
            thegn_svc::git::DiffCount::Exact(310),
            thegn_svc::git::DiffCount::Exact(84),
        )),
        ..Default::default()
    });
    let model = FrameModel {
        sidebar_rows: vec![ws, wt],
        sidebar_selected: 1,
        sidebar_focused: false,
        sidebar_display: crate::sidebar_view::SidebarDisplay {
            detail_when: thegn_core::config::DetailWhen::Focused,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut s = Surface::new(rect.cols, rect.rows);
    draw_sidebar(&mut s, rect, &model);
    let text = s.screen_chars_to_string();
    // No focus → no detail line, so the branch-vs-base stat is absent.
    assert!(
        !text.contains("+310"),
        "detail hidden when unfocused: {text:?}"
    );
}

#[test]
fn sidebar_renders_disk_size_badge() {
    use crate::sidebar::RowKind;
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 40,
        rows: 6,
    };
    let mut ws = row(RowKind::Workspace, "app");
    ws.collapsed = false;
    let mut wt = row(RowKind::Worktree, "feat");
    wt.disk_bytes = Some(70 * 1024 * 1024 * 1024); // 70G
    wt.target_bytes = Some(60 * 1024 * 1024 * 1024);
    let model = FrameModel {
        sidebar_rows: vec![ws, wt],
        // The disk size rides the expanded detail line of the selected row,
        // which shows while the sidebar owns focus.
        sidebar_selected: 1,
        sidebar_focused: true,
        ..Default::default()
    };
    let mut s = Surface::new(40, 6);
    draw_sidebar(&mut s, rect, &model);
    let text = s.screen_chars_to_string();
    assert!(
        text.contains("70G"),
        "size badge shows human size: {text:?}"
    );
}

#[test]
fn masthead_disk_widget_shows_free_pct_with_inverted_colors() {
    let mut model = FrameModel::default();
    // High free → normal (dim); low free → red; mid → amber. Defaults:
    // warn 15, critical 5.
    model.stats.disk_free_pct = Some(72);
    let hi = masthead_widget("disk", &model).expect("disk widget present");
    assert!(hi.text.contains("72%"), "shows free %: {:?}", hi.text);
    assert_eq!(hi.fg, col(S::Dim), "ample free → dim");

    model.stats.disk_free_pct = Some(12);
    assert_eq!(
        masthead_widget("disk", &model).unwrap().fg,
        theme_color(theme::AMBER),
        "low free → amber"
    );

    model.stats.disk_free_pct = Some(3);
    assert_eq!(
        masthead_widget("disk", &model).unwrap().fg,
        theme_color(theme::RED),
        "critically low free → red"
    );

    // Absent until sampled.
    model.stats.disk_free_pct = None;
    assert!(masthead_widget("disk", &model).is_none());
}

#[test]
fn masthead_network_widget_selects_medium_icon_and_preserves_rates() {
    use thegn_metrics::NetMedium;

    let glyphs = crate::caps::active_glyphs();
    let mut model = FrameModel::default();
    model.bars.top_right = vec!["net".into()];
    model.stats.net_bps = Some((1536, 1024));

    model.stats.net_medium = NetMedium::Ethernet;
    let ethernet = masthead_widget("net", &model).expect("network rates present");
    assert_eq!(
        ethernet.text,
        format!(
            "{} {}{} {}{}",
            glyphs.net_wired,
            glyphs.arrow_down,
            thegn_metrics::fmt_rate(1536),
            glyphs.arrow_up,
            thegn_metrics::fmt_rate(1024)
        ),
        "Ethernet uses the wired glyph and keeps aggregate rate formatting"
    );

    model.stats.net_medium = NetMedium::Wifi;
    assert!(
        masthead_widget("net", &model)
            .unwrap()
            .text
            .starts_with(glyphs.net_wifi)
    );
    crate::caps::test_override::with_unicode(thegn_core::termcaps::UnicodeLevel::Ascii, || {
        let ascii_glyphs = crate::caps::active_glyphs();
        let wifi = masthead_widget("net", &model).unwrap();
        assert!(ascii_glyphs.net_wifi.is_ascii());
        assert!(wifi.text.starts_with(ascii_glyphs.net_wifi));
    });

    model.stats.net_medium = NetMedium::Unknown;
    assert!(
        masthead_widget("net", &model)
            .unwrap()
            .text
            .starts_with(glyphs.net_generic)
    );

    model.stats_icons.net_icon = "NET".into();
    assert!(
        masthead_widget("net", &model)
            .unwrap()
            .text
            .starts_with("NET")
    );

    let wide = crate::masthead::masthead_layout(&model, 80, None).right_spans;
    assert!(
        wide.iter()
            .any(|(id, _, _)| id == &BarItemId::Widget("net".into()))
    );
    let narrow_layout = crate::masthead::masthead_layout(&model, 12, None);
    assert!(
        narrow_layout
            .right_spans
            .iter()
            .all(|(id, _, _)| id != &BarItemId::Widget("net".into())),
        "network widget sheds cleanly when the masthead is too narrow"
    );
    let left_width = crate::seg::seg_width(&narrow_layout.left);
    let right_width = crate::seg::seg_width(&narrow_layout.right);
    assert!(left_width + right_width + usize::from(right_width > 0) <= 12);
}

#[test]
fn bottombar_disk_widget_shows_active_worktree_size() {
    let mut model = FrameModel::default();
    assert!(
        bottombar_widget("disk", &model).is_none(),
        "hidden when size unknown"
    );
    model.active_worktree_disk = Some(7 * 1024 * 1024 * 1024); // 7G
    let wdg = bottombar_widget("disk", &model).expect("disk widget present");
    assert_eq!(wdg.text, "7GB");
}

#[test]
fn statusbar_disk_badge_trips_on_low_free_space() {
    let chrome = layout::compute(160, 10, false, false);
    // The badge glyph is configurable (`[stats] disk_icon`); assert on the
    // model's own icon so the test tracks the default instead of hardcoding it.
    let icon = FrameModel::default().stats_icons.disk_icon.clone();
    assert!(!icon.is_empty(), "default disk icon configured");
    // Default thresholds: warn 15%, critical 10% free.
    let mk = |free_pct: Option<u8>| -> String {
        let mut model = FrameModel::default();
        model.stats.disk_free_pct = free_pct;
        let mut s = Surface::new(160, 10);
        draw_statusbar(&mut s, chrome.statusbar, &model);
        s.screen_chars_to_string()
    };
    // The chip glyph is configurable (`[stats] disk_icon`); assert on the
    // resolved default rather than a hard-coded codepoint.
    let icon = thegn_core::config::StatsConfig::default().disk_icon;
    // Ample free → silent (clean is quiet).
    assert!(!mk(Some(72)).contains(&icon), "silent when ample free");
    // At/below the warn line → the disk chip appears.
    assert!(mk(Some(12)).contains(&icon), "trips at low free");
    // Critically low → still shows (color asserted elsewhere).
    assert!(mk(Some(3)).contains(&icon), "trips at critical free");
    // Not yet sampled → silent.
    assert!(!mk(None).contains(&icon), "silent until sampled");
}

#[test]
fn sidebar_omits_zero_badges() {
    use crate::sidebar::RowKind;
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 40,
        rows: 6,
    };
    let mut ws = row(RowKind::Workspace, "app");
    ws.collapsed = false;
    let mut wt = row(RowKind::Worktree, "feat");
    // All zero/none: no badges should render.
    wt.pr_count = Some(0);
    wt.unread_count = 0;
    wt.alert_count = 0;
    let model = FrameModel {
        sidebar_rows: vec![ws, wt],
        ..Default::default()
    };
    let mut s = Surface::new(40, 6);
    draw_sidebar(&mut s, rect, &model);
    let text = s.screen_chars_to_string();
    assert!(
        !text.contains('\u{2b21}'),
        "no PR badge when zero: {text:?}"
    );
    assert!(
        !text.contains('\u{2709}'),
        "no unread badge when zero: {text:?}"
    );
    assert!(
        !text.contains('\u{26a0}'),
        "no alert badge when zero: {text:?}"
    );
}

#[test]
fn dir_workspace_renders_folder_glyph() {
    use crate::sidebar::RowKind;
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 30,
        rows: 4,
    };
    let mut repo_ws = row(RowKind::Workspace, "repo-ws");
    repo_ws.dir = false;
    let mut dir_ws = row(RowKind::Workspace, "scratch");
    dir_ws.dir = true;
    let model = FrameModel {
        sidebar_rows: vec![repo_ws, dir_ws],
        ..Default::default()
    };
    let mut s = Surface::new(30, 4);
    draw_sidebar(&mut s, rect, &model);
    let text = s.screen_chars_to_string();
    // The dir workspace carries the home/dir glyph; the repo one does not.
    // (BMP ⌂ from the caps table — no emoji in chrome.)
    assert!(text.contains('\u{2302}'), "dir glyph ⌂: {text:?}");
    assert!(text.contains("scratch") && text.contains("repo-ws"));
}

/// A tall sidebar with one workspace + several worktrees; `n` rows total.
fn many_rows(n: usize) -> Vec<crate::sidebar::SidebarRow> {
    use crate::sidebar::RowKind;
    let mut rows = vec![row(RowKind::Workspace, "app")];
    for i in 0..n {
        rows.push(row(RowKind::Worktree, &format!("wt{i}")));
    }
    rows
}

/// Two workspace subtrees back to back — the THE-64 shape the separator gap
/// exists for. A sibling of `many_rows` (which stays one-workspace on purpose;
/// existing tests depend on its shape).
fn two_workspaces() -> Vec<crate::sidebar::SidebarRow> {
    use crate::sidebar::RowKind;
    vec![
        row(RowKind::Workspace, "alpha"),
        row(RowKind::Worktree, "alpha-wt"),
        row(RowKind::Workspace, "beta"),
        row(RowKind::Worktree, "beta-wt"),
    ]
}

#[test]
fn nav_hints_footer_shown_only_when_focused_with_spare_room() {
    // The navigation-tips footer rides the empty tail of the column, so it must
    // appear only when (a) the sidebar is focused and (b) the laid-out rows
    // leave genuine blank space below them — never pushing a row or scrolling.
    let tall = Rect {
        x: 0,
        y: 0,
        cols: 30,
        rows: 40,
    };
    let rows = many_rows(3); // a short list under a very tall column → lots of tail

    // Focused + spare room → footer present, anchored to the tail, above metrics.
    let focused = FrameModel {
        sidebar_rows: rows.clone(),
        sidebar_selected: 0,
        sidebar_focused: true,
        ..Default::default()
    };
    let frame = build_sidebar(&focused, tall, focused.sidebar_scroll);
    let hints = frame
        .hints
        .expect("focused tall column reveals the hints footer");
    // It sits below the last rendered row (fills the blank tail, no overlap).
    let last_row_bottom = frame.rows.iter().map(|p| p.y + p.height).max().unwrap_or(0);
    assert!(
        hints.y >= last_row_bottom,
        "footer clears the rows: {hints:?}"
    );
    assert_eq!(
        hints.y + hints.rows,
        tall.y + tall.rows,
        "footer anchors to the bottom"
    );

    // Unfocused → no footer (resting view stays uncluttered).
    let unfocused = FrameModel {
        sidebar_focused: false,
        ..focused.clone()
    };
    assert!(
        build_sidebar(&unfocused, tall, unfocused.sidebar_scroll)
            .hints
            .is_none(),
        "an unfocused sidebar shows no hints"
    );

    // Focused but the list fills the column → no blank tail → no footer.
    let short = Rect {
        x: 0,
        y: 0,
        cols: 30,
        rows: 8,
    };
    let packed = FrameModel {
        sidebar_rows: many_rows(20),
        sidebar_focused: true,
        ..Default::default()
    };
    assert!(
        build_sidebar(&packed, short, packed.sidebar_scroll)
            .hints
            .is_none(),
        "a full list leaves no room for hints"
    );
}

#[test]
fn build_sidebar_and_click_hit_test_round_trip() {
    // Every rendered row's [y, y+height) maps back to its own visible index
    // via `hit_rows`/`row_at` — the contract that keeps clicks aligned with
    // paint even when the cursor row expands to two lines.
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 40,
        rows: 12,
    };
    let mut rows = many_rows(4);
    // Give the selected worktree (visible index 2) secondary metadata so it
    // expands to a 2-row placement.
    rows[2].disk_bytes = Some(1024);
    let model = FrameModel {
        sidebar_rows: rows,
        sidebar_selected: 2,
        sidebar_focused: true,
        ..Default::default()
    };
    let frame = build_sidebar(&model, rect, model.sidebar_scroll);
    let cursor_row = frame.rows.iter().find(|p| p.visible_index == 2).unwrap();
    assert_eq!(cursor_row.height, 2, "selected row with detail expands");
    assert!(cursor_row.cursor_bar, "focused cursor draws the bar");

    let hits = hit_rows(&model, rect);
    for p in &frame.rows {
        for dy in 0..p.height {
            let found = row_at(&hits, p.y + dy).map(|h| h.visible_index);
            assert_eq!(
                found,
                Some(p.visible_index),
                "click on row {} line {dy} resolves to itself",
                p.visible_index
            );
        }
    }

    // A project boundary is a tint now, not a gap: consecutive workspace
    // headers are plain 1-row placements, and every screen line still resolves
    // to its own placement.
    let blocks = FrameModel {
        sidebar_rows: two_workspaces(),
        sidebar_focused: false,
        ..Default::default()
    };
    let frame = build_sidebar(&blocks, rect, blocks.sidebar_scroll);
    assert!(
        frame.rows.iter().all(|p| p.lead_gap == 0),
        "a workspace header no longer owns a separator line"
    );
    let hits = hit_rows(&blocks, rect);
    for p in &frame.rows {
        for dy in 0..p.height {
            let found = row_at(&hits, p.y + dy).map(|h| h.visible_index);
            assert_eq!(
                found,
                Some(p.visible_index),
                "click on row {} line {dy} resolves to itself (blocks)",
                p.visible_index
            );
        }
    }
}

/// The rect used by the overflow tests: header + blank leaves ~4 list rows,
/// so `many_rows(20)` cannot possibly fit.
fn overflow_rect() -> Rect {
    Rect {
        x: 0,
        y: 0,
        cols: 30,
        rows: 6,
    }
}

#[test]
fn scroll_to_reveal_keeps_the_cursor_row_laid_out() {
    // The selected row must always be reachable, however far down it is.
    // `build_sidebar` no longer chases the cursor itself (that would make paint
    // depend on a policy the hit-test can't see) — `scroll_to_reveal` is the
    // reveal policy, and the state layer feeds its result back in.
    let rect = overflow_rect();
    let rows = many_rows(20);
    for sel in [0usize, 5, 12, 20] {
        let model = FrameModel {
            sidebar_rows: rows.clone(),
            sidebar_selected: sel,
            ..Default::default()
        };
        let geom = crate::sidebar_view::sidebar_geom(&model, rect);
        let scroll = scroll_to_reveal(&geom.heights, geom.cursor, geom.list_rows, 0);
        let frame = build_sidebar(&model, rect, scroll);
        assert!(
            frame.rows.iter().any(|p| p.visible_index == sel),
            "selected row {sel} is rendered (scroll={scroll})"
        );
    }
}

#[test]
fn scroll_to_reveal_keeps_cursor_in_window() {
    // Uniform 1-row heights, a 4-row window.
    let heights = vec![1usize; 10];
    assert_eq!(scroll_to_reveal(&heights, 0, 4, 0), 0);
    assert_eq!(scroll_to_reveal(&heights, 6, 4, 0), 3);
    assert_eq!(scroll_to_reveal(&heights, 2, 4, 8), 2);
    assert_eq!(scroll_to_reveal(&[], 0, 4, 0), 0);
    assert_eq!(scroll_to_reveal(&heights, 0, 0, 0), 0);
}

#[test]
fn last_row_is_reachable_when_the_list_overflows() {
    // THE reported bug: the bottom-most row must be reachable AND fully
    // painted, and the "N more" chip must go quiet once it is. Before the
    // scroll model there was no offset that could show it — the window was
    // derived from the cursor and had no upper bound.
    let rect = overflow_rect();
    let model = FrameModel {
        sidebar_rows: many_rows(20),
        sidebar_selected: 0, // cursor stays at the TOP; only the window moves
        ..Default::default()
    };
    let geom = crate::sidebar_view::sidebar_geom(&model, rect);
    let max = crate::sidebar_view::max_sidebar_scroll(&geom.heights, geom.list_rows);
    let frame = build_sidebar(&model, rect, max);

    let last = frame.rows.last().expect("rows laid out");
    let visible_len = model.sidebar_rows.iter().filter(|r| r.visible).count();
    assert_eq!(
        last.visible_index,
        visible_len - 1,
        "the final row is laid out at max scroll"
    );
    assert_eq!(
        last.height, geom.heights[last.visible_index],
        "the final row is fully painted, not clipped"
    );
    assert!(
        frame.overflow_below.is_none(),
        "nothing is hidden below once scrolled to the end"
    );
    assert_eq!(frame.window.hidden_below, 0);
    // Something IS hidden above now, and the chip says so.
    assert!(frame.overflow_above.is_some(), "rows scrolled off the top");
}

#[test]
fn overflow_affordances_announce_a_clipped_tail() {
    // Truncation must never be silent — that is what made a clipped row
    // indistinguishable from a deleted workspace.
    let rect = overflow_rect();
    let model = FrameModel {
        sidebar_rows: many_rows(20),
        sidebar_selected: 0,
        ..Default::default()
    };
    let frame = build_sidebar(&model, rect, 0);
    let chip = frame.overflow_below.expect("a clipped tail is announced");
    let visible_len = model.sidebar_rows.iter().filter(|r| r.visible).count();
    let shown = frame.rows.len();
    assert_eq!(chip.hidden, visible_len - shown);
    assert!(
        frame.overflow_above.is_none(),
        "nothing hidden above at top"
    );
    assert!(
        frame.scrollbar.is_some(),
        "an overflowing list reserves the gutter"
    );
    assert_eq!(
        frame.content_cols,
        rect.cols - 1,
        "the gutter comes out of the content columns"
    );
    // Chip and gutter must not overlap: the chip lives inside `content_cols`.
    let bar = frame.scrollbar.unwrap();
    assert!(
        chip.rect.x + chip.rect.cols <= bar.x,
        "chip clears the gutter"
    );
    assert!(chip.rect.y < rect.y + rect.rows, "chip is on screen");
}

#[test]
fn overflow_affordances_never_steal_a_click() {
    // Both affordances are overlays, absent from `frame.rows` — so hit-testing
    // resolves a click on either to the real row beside it, and reserving the
    // gutter cannot shift any row's hit target.
    let rect = overflow_rect();
    let model = FrameModel {
        sidebar_rows: many_rows(20),
        sidebar_selected: 0,
        ..Default::default()
    };
    let frame = build_sidebar(&model, rect, 0);
    let hits = hit_rows(&model, rect);
    assert_eq!(
        hits.len(),
        frame.rows.len(),
        "no affordance leaked into the hit table"
    );
    let chip = frame.overflow_below.unwrap();
    assert_eq!(
        row_at(&hits, chip.rect.y).map(|h| h.visible_index),
        frame.rows.last().map(|p| p.visible_index),
        "a click on the chip lands on the row under it"
    );
}

#[test]
fn a_list_that_fits_shows_no_affordance() {
    // The affordances (and the gutter's column) must be strictly opt-in on
    // overflow, so an ordinary sidebar renders exactly as it did before.
    let tall = Rect {
        x: 0,
        y: 0,
        cols: 30,
        rows: 40,
    };
    let model = FrameModel {
        sidebar_rows: many_rows(3),
        sidebar_focused: true,
        ..Default::default()
    };
    let frame = build_sidebar(&model, tall, 0);
    assert!(frame.overflow_below.is_none() && frame.overflow_above.is_none());
    assert!(frame.scrollbar.is_none());
    assert_eq!(frame.content_cols, tall.cols);
    // The NAVIGATE footer only exists when there is blank tail — i.e. exactly
    // when nothing overflows. The two are mutually exclusive by construction.
    assert!(frame.hints.is_some());
}

#[test]
fn a_clipped_section_heading_paints_its_banner_not_its_gap() {
    // A section banner carries a leading blank "breathing gap" line, and
    // `draw_lines` keeps a clipped row's FIRST `height` lines — so a banner
    // clipped to one row used to paint the GAP and nothing else: an invisible
    // row that still consumed a screen line. Trim the gap instead.
    use crate::sidebar::RowKind;
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 30,
        rows: 6, // header + blank ⇒ 4 list rows
    };
    // Three 1-line rows then the banner, which wants 2 (gap + title) but has 1.
    let mut rows = vec![
        row(RowKind::Workspace, "app"),
        row(RowKind::Worktree, "wt0"),
        row(RowKind::Worktree, "wt1"),
    ];
    rows.push(row(RowKind::SectionHeading, "TERMINALS"));
    let model = FrameModel {
        sidebar_rows: rows,
        ..Default::default()
    };
    let frame = build_sidebar(&model, rect, 0);
    let banner = frame
        .rows
        .iter()
        .find(|p| p.visible_index == 3)
        .expect("the banner is laid out");
    assert_eq!(banner.height, 1, "clipped to the last list row");
    assert_ne!(
        banner.lines.first(),
        Some(&crate::seg::Line::Blank),
        "the surviving line is the banner, not the gap"
    );

    let mut s = Surface::new(rect.cols, rect.rows);
    draw_sidebar(&mut s, rect, &model);
    assert!(
        s.screen_chars_to_string().contains("TERMINALS"),
        "a clipped banner is still legible on screen"
    );
}

#[test]
fn focusing_the_sidebar_announces_the_tail_it_hides() {
    // `FocusDetail::All` doubles every worktree row's height on focus. That is
    // no longer the default, but when it is set the rows it pushes off the
    // bottom must be reported rather than silently dropped — this is the exact
    // "the last workspace vanished when I clicked the sidebar" report.
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 30,
        rows: 12, // fits 10 single-height rows exactly
    };
    let mut rows = many_rows(8);
    for r in rows.iter_mut() {
        r.disk_bytes = Some(1024); // gives every worktree row a detail line
    }
    let display = crate::sidebar_view::SidebarDisplay {
        focus_detail: thegn_core::config::FocusDetail::All,
        detail_when: thegn_core::config::DetailWhen::Focused,
        ..Default::default()
    };

    let unfocused = FrameModel {
        sidebar_rows: rows.clone(),
        sidebar_display: display.clone(),
        sidebar_focused: false,
        ..Default::default()
    };
    assert_eq!(
        build_sidebar(&unfocused, rect, 0).window.hidden_below,
        0,
        "the whole list fits while unfocused"
    );

    let focused = FrameModel {
        sidebar_focused: true,
        ..unfocused.clone()
    };
    let frame = build_sidebar(&focused, rect, 0);
    assert!(
        frame.window.hidden_below > 0,
        "focus doubles the row heights and pushes the tail off"
    );
    assert!(
        frame.overflow_below.is_some(),
        "and the tail it hides is announced, not silently dropped"
    );
}

#[test]
fn rail_mode_renders_dots_not_full_rows() {
    use crate::sidebar::{ActivityState, RowKind};
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 4,
        rows: 8,
    };
    let mut wt = row(RowKind::Worktree, "feature");
    wt.activity = ActivityState::Active;
    let model = FrameModel {
        sidebar_rows: vec![row(RowKind::Workspace, "app"), wt],
        sidebar_rail: true,
        ..Default::default()
    };
    let mut s = Surface::new(4, 8);
    draw_sidebar(&mut s, rect, &model);
    let text = s.screen_chars_to_string();
    // The rail shows the worktree's initial but not the full label or the
    // "WORKSPACES" header.
    assert!(text.contains('f'), "rail worktree initial: {text:?}");
    assert!(
        !text.contains("WORKSPACES"),
        "rail omits the header: {text:?}"
    );
    assert!(
        !text.contains("feature"),
        "rail omits full labels: {text:?}"
    );
}

#[test]
fn clear_frame_removes_stale_cells_from_logical_surface() {
    let mut s = Surface::new(20, 3);
    draw_text(&mut s, 0, 0, "STALE", col(S::Text), col(S::Bg1), 20);
    assert!(s.screen_chars_to_string().contains("STALE"));

    clear_frame(&mut s);
    let text = s.screen_chars_to_string();
    assert!(!text.contains("STALE"), "logical clear removes old cells");
}
#[test]
fn plugin_view_is_host_rendered_with_semantic_roles() {
    use thegn_core::plugin_api::{Span, StyleRole, View};

    let mut s = Surface::new(20, 1);
    let view = View::line([
        Span::styled("ok", StyleRole::Accent),
        Span::styled(" warn", StyleRole::Warning),
    ]);
    draw_plugin_view(
        &mut s,
        Rect {
            x: 0,
            y: 0,
            cols: 20,
            rows: 1,
        },
        &view,
        theme::TEAL,
    );

    let text = s.screen_chars_to_string();
    assert!(text.contains("ok warn"), "{text:?}");
}

/// Regression: the `update` chip is a `Widget` pushed after the badges, and a
/// widget only got a separator after another widget, so it was painted flush
/// against the preceding badge chip with no gap.
#[test]
fn widget_after_a_badge_keeps_a_one_cell_gap() {
    use crate::seg::{Seg, Tok};
    let items = vec![
        (
            BarItemId::Badge(BarBadge::Attention),
            vec![Seg::chip(Tok::Slot(S::Dim), " a ")],
        ),
        (
            BarItemId::Widget("update".into()),
            vec![Seg::chip(Tok::Slot(S::Dim), " u ")],
        ),
    ];
    let (_, spans) = statusbar_right_layout(&items, None);
    // Badge: leading space at 0, chip at 1..4; then a gap at 4, update at 5.
    assert_eq!(spans[0].1, 1);
    assert_eq!(spans[1].1, 5, "{spans:?}");
}

/// Regression: a plugin span holding a zero-width control (U+200B) advanced the
/// cursor by its raw width (2) but painted three cells (`a�b`), so the next
/// span overwrote the `b`.
#[test]
fn plugin_view_advances_by_the_sanitized_span_width() {
    use thegn_core::plugin_api::{Span, StyleRole, View};

    let mut s = Surface::new(20, 1);
    let view = View::line([
        Span::styled("a\u{200B}b", StyleRole::Default),
        Span::styled("c", StyleRole::Default),
    ]);
    draw_plugin_view(
        &mut s,
        Rect {
            x: 0,
            y: 0,
            cols: 20,
            rows: 1,
        },
        &view,
        theme::TEAL,
    );
    let text = s.screen_chars_to_string();
    assert!(text.starts_with("a\u{FFFD}bc"), "{text:?}");
}

/// Regression: a leading combining grapheme has zero Unicode display width,
/// but the terminal surface reserves a cell for it; clipping and the next
/// span's origin must use the same painted-cell measure.
#[test]
fn plugin_view_clips_and_advances_by_painted_grapheme_width() {
    use thegn_core::plugin_api::{Span, StyleRole, View};

    let view = View::line([
        Span::styled("\u{0301}ab", StyleRole::Default),
        Span::styled("cd", StyleRole::Default),
    ]);
    let mut surface = Surface::new(4, 1);
    draw_plugin_view(
        &mut surface,
        Rect {
            x: 0,
            y: 0,
            cols: 4,
            rows: 1,
        },
        &view,
        theme::TEAL,
    );
    let text = surface.screen_chars_to_string();
    assert!(text.starts_with("\u{0301}abc"), "{text:?}");
    assert!(!text.contains('d'), "second span must be clipped: {text:?}");
}

/// Regression: the worktree leaf was measured raw but painted sanitized, so a
/// zero-width character in the name made the label one cell wider than its
/// reservation and the issue badge painted over its last letter.
#[test]
fn worktree_label_reserves_its_sanitized_width() {
    let model = FrameModel {
        worktree: "app/fe\u{200B}at".into(),
        tabs: vec!["1".into(), "2".into()],
        panel: crate::panel::PanelData {
            tracker_links: vec!["linear:ABC-412".into()],
            tracker_issues: vec![thegn_core::issue::Issue {
                id: "linear:ABC-412".into(),
                number: "412".into(),
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 80,
        rows: 1,
    };
    let mut s = Surface::new(80, 1);
    draw_center_tabs(&mut s, strip, &model);
    let text = s.screen_chars_to_string();
    assert!(
        text.contains("fe\u{FFFD}at \u{25c8}412"),
        "label and badge must both be whole: {text:?}"
    );
}

/// Regression: a worktree leaf beginning with a standalone combining mark
/// reserves one painted cell for it, so the issue badge must not overwrite the
/// label and the first tab chip must start after the reserved gap.
#[test]
fn worktree_label_with_leading_combining_mark_keeps_badge_and_tab_gap() {
    let model = FrameModel {
        worktree: "app/\u{0301}feat".into(),
        tabs: vec!["1".into(), "2".into()],
        panel: crate::panel::PanelData {
            tracker_links: vec!["linear:ABC-412".into()],
            tracker_issues: vec![thegn_core::issue::Issue {
                id: "linear:ABC-412".into(),
                number: "412".into(),
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 80,
        rows: 1,
    };
    let mut s = Surface::new(80, 1);
    draw_center_tabs(&mut s, strip, &model);
    let text = s.screen_chars_to_string();
    assert!(
        text.contains("\u{0301}feat \u{25c8}412"),
        "label and badge must both be whole: {text:?}"
    );
    let row: Vec<char> = text.chars().collect();
    let badge: Vec<char> = " \u{25c8}412".chars().collect();
    let badge_start = row
        .windows(badge.len())
        .position(|cells| cells == badge.as_slice())
        .expect("full sanitized issue badge should be painted");
    let first_tab = strip_chip_spans(&model, strip)
        .first()
        .expect("first tab should have a hit span")
        .0;
    assert!(
        first_tab >= badge_start + badge.len() + 2,
        "first tab hit at {first_tab} overlaps badge ending at {}: {text:?}",
        badge_start + badge.len()
    );
}

/// Regression: the relaunch overlay drew raw foreground argv, exposing a
/// credential argument that the program itself never printed. The displayed
/// command must be redacted while the relaunch prompt stays visible.
#[test]
fn relaunch_overlay_redacts_credentials_and_keeps_prompt() {
    let mut s = Surface::new(260, 1);
    let content = Rect {
        x: 0,
        y: 0,
        cols: 260,
        rows: 1,
    };
    draw_relaunch_overlay(
        &mut s,
        content,
        "mytool --token=HUNT_SECRET --api-key 'HUNT PASS' --header 'Authorization: Bearer HUNT_BEARER' https://user:HUNT_URL@build-host-1.example/path",
    );
    let text = s.screen_chars_to_string();
    assert!(!text.contains("HUNT"), "credential leaked: {text:?}");
    assert!(
        text.contains("***redacted***"),
        "redaction marker missing: {text:?}"
    );
    assert!(text.contains("mytool"), "program hidden: {text:?}");
    assert!(
        text.contains("Enter to relaunch"),
        "relaunch prompt missing: {text:?}"
    );
    assert!(
        text.contains("Esc to dismiss"),
        "dismiss hint missing: {text:?}"
    );
}

/// Regression: the issue badge itself must be measured after sanitization, or
/// zero-width characters in its number let the first tab chip overwrite it.
#[test]
fn issue_badge_reserves_its_sanitized_width_before_tab_hits() {
    let model = FrameModel {
        worktree: "example-host/feature".into(),
        tabs: vec!["1".into(), "2".into()],
        panel: crate::panel::PanelData {
            tracker_links: vec!["linear:ABC-412".into()],
            tracker_issues: vec![thegn_core::issue::Issue {
                id: "linear:ABC-412".into(),
                number: "4\u{200B}\u{200B}\u{200B}12".into(),
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 80,
        rows: 1,
    };
    let mut surface = Surface::new(80, 1);
    draw_center_tabs(&mut surface, strip, &model);
    let row: Vec<char> = surface.screen_chars_to_string().chars().collect();
    let badge: Vec<char> = "feature \u{25c8}4\u{FFFD}\u{FFFD}\u{FFFD}12"
        .chars()
        .collect();
    let badge_start = row
        .windows(badge.len())
        .position(|cells| cells == badge.as_slice())
        .expect("full sanitized issue badge should be painted");
    let first_tab = strip_chip_spans(&model, strip)
        .first()
        .expect("first tab should have a hit span")
        .0;
    assert!(
        first_tab >= badge_start + badge.len(),
        "first tab hit at {first_tab} overlaps badge ending at {}",
        badge_start + badge.len()
    );
}

/// Regression: pin chips were right-aligned by their raw width, but their segs
/// paint sanitized text, so a zero-width character in a label pushed the
/// chip's closing pad past the strip edge.
#[test]
fn pin_chips_right_align_by_sanitized_width() {
    let model = FrameModel {
        pins: vec![crate::pins::PinChip {
            index: 1,
            label: "a\u{200B}b".into(),
            glyph: 'x',
        }],
        ..Default::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 30,
        rows: 1,
    };
    let mut s = Surface::new(30, 1);
    draw_center_tabs(&mut s, strip, &model);
    let text = s.screen_chars_to_string();
    let row = text.lines().next().unwrap_or_default();
    assert!(row.ends_with(" x a\u{FFFD}b "), "{row:?}");
    assert_eq!(pin_chip_hit(&model, strip, 29), Some(1));
}

#[test]
fn plugin_span_slots_resolve_through_palette_with_role_fallback() {
    use thegn_core::plugin_api::{SPAN_SLOTS, Span, StyleRole};

    // Every advertised slot name resolves through the shared core vocabulary,
    // so the schema list and frontend adapter cannot drift apart.
    for name in SPAN_SLOTS {
        let slot = plugin_span_slot(name).expect("advertised slot maps");
        assert_eq!(slot.label(), name, "shared slot label {name}");
    }
    // A known slot takes the palette color, not the role color.
    let dim = Span::slotted("x", StyleRole::Default, "dim");
    assert_eq!(plugin_span_color(&dim, theme::TEAL), col(S::Dim));
    // The accent slot follows the per-worktree accent passed in, as the role does.
    let accent = Span::slotted("x", StyleRole::Default, "accent");
    assert_eq!(
        plugin_span_color(&accent, theme::TEAL),
        theme_color(theme::TEAL)
    );
    // Unknown names, background-ish names and missing slots keep the role color.
    let unknown = Span::slotted("x", StyleRole::Warning, "bg0");
    assert_eq!(
        plugin_span_color(&unknown, theme::TEAL),
        plugin_role_color(StyleRole::Warning, theme::TEAL)
    );
    let none = Span::styled("x", StyleRole::Faint);
    assert_eq!(plugin_span_color(&none, theme::TEAL), col(S::Faint));
}

#[test]
fn center_tabs_show_worktree_label_and_chips() {
    let mut s = Surface::new(80, 2);
    let model = FrameModel {
        worktree: "school/home".into(),
        tabs: vec!["1".into(), "2".into()],
        active_tab: 1,
        ..Default::default()
    };
    let strip = Rect {
        x: 0,
        y: 1,
        cols: 80,
        rows: 1,
    };
    draw_center_tabs(&mut s, strip, &model);
    let row = &lines(&s)[1];
    // The slug prefix renders uppercased, the leaf in accent, the chips
    // as padded pills after the label.
    assert!(row.contains("SCHOOL \u{25b8} home"), "{row:?}");
    let leaf_at = row.find(" home").unwrap();
    assert!(row[leaf_at..].contains(" 1 "), "{row:?}");
    assert!(row[leaf_at..].contains(" 2 "), "{row:?}");
    // Hit-test agrees with the rendered chip positions: the spans say
    // where chips draw, and a hit inside the first span returns tab 0.
    let spans = strip_chip_spans(&model, strip);
    assert_eq!(spans.len(), 2);
    assert_eq!(center_tab_hit(&model, strip, spans[0].0), Some(0));
    assert_eq!(center_tab_hit(&model, strip, spans[1].0 + 1), Some(1));
    assert_eq!(center_tab_hit(&model, strip, 0), None);
    // And the drawn cell at the first span really is the chip text.
    let chip0: String = row.chars().skip(spans[0].0).take(spans[0].1).collect();
    assert_eq!(chip0, " 1 ");
}

#[test]
fn tab_strip_click_each_cell_hits_its_tab() {
    let model = FrameModel {
        tabs: vec!["editor".into(), "shell".into(), "logs".into()],
        active_tab: 1,
        worktree: "example-host/feature".into(),
        ..Default::default()
    };
    let strip = Rect {
        x: 0,
        y: 1,
        cols: 80,
        rows: 1,
    };
    let mut surface = Surface::new(strip.cols, strip.y + strip.rows);
    draw_center_tabs(&mut surface, strip, &model);
    let painted = lines(&surface).remove(strip.y);
    let chips = strip_chip_layout(&model, strip);
    let spans = strip_chip_spans(&model, strip);

    for chip in &chips {
        let painted_cells: String = painted.chars().skip(chip.x).take(chip.width).collect();
        if let Some(index) = chip.tab_index {
            assert_eq!(painted_cells, format!(" {} ", chip.text));
            for x in chip.x..chip.x + chip.width {
                assert_eq!(center_tab_hit(&model, strip, x), Some(index), "x={x}");
                assert_eq!(
                    center_tab_action(&model, strip, x, strip.y),
                    Some(crate::element::ElementAction::SelectTab(index)),
                    "painted tab action at x={x}"
                );
            }
        } else {
            assert_eq!(painted_cells, chip.text);
            for x in chip.x..chip.x + chip.width {
                assert_eq!(center_tab_hit(&model, strip, x), None, "overflow x={x}");
                assert_eq!(
                    center_tab_action(&model, strip, x, strip.y),
                    Some(crate::element::ElementAction::TabOverflow(
                        chip.overflow_target.unwrap_or(model.active_tab)
                    )),
                    "painted overflow action at x={x}"
                );
            }
        }
    }
    assert_eq!(spans.len(), model.tabs.len());
    let tab_actions: Vec<Option<crate::element::ElementAction>> = (0..strip.cols)
        .map(|x| {
            chips.iter().find_map(|chip| {
                (chip.tab_index.is_some() && x >= chip.x && x < chip.x + chip.width)
                    .then(|| crate::element::ElementAction::SelectTab(chip.tab_index.unwrap()))
                    .or_else(|| {
                        (chip.tab_index.is_none() && x >= chip.x && x < chip.x + chip.width).then(
                            || {
                                crate::element::ElementAction::TabOverflow(
                                    chip.overflow_target.unwrap_or(model.active_tab),
                                )
                            },
                        )
                    })
            })
        })
        .collect();
    for (x, expected) in tab_actions.iter().enumerate() {
        assert_eq!(
            center_tab_action(&model, strip, x, strip.y),
            expected.clone(),
            "x={x}"
        );
        let expected_hit = chips.iter().find_map(|chip| {
            chip.tab_index.filter(|_| {
                x >= chip.x && x < (chip.x + chip.width + 1).min(strip_chip_end(&model, strip))
            })
        });
        assert_eq!(center_tab_hit(&model, strip, x), expected_hit, "x={x}");
    }
    for y in [strip.y.saturating_sub(1), strip.y + strip.rows] {
        for x in 0..strip.cols {
            assert_eq!(center_tab_action(&model, strip, x, y), None, "x={x}, y={y}");
        }
    }
    // center_tab_hit intentionally widens tab targets by one spacing column;
    // that column is not part of the exact action span.
    for (chip, next) in chips.iter().zip(chips.iter().skip(1)) {
        let gap = chip.x + chip.width;
        if gap < next.x {
            assert_eq!(center_tab_hit(&model, strip, gap), chip.tab_index);
            assert_eq!(center_tab_action(&model, strip, gap, strip.y), None);
        }
    }
    assert_eq!(center_tab_action(&model, strip, strip.cols, strip.y), None);
}

#[test]
fn hit_table_rebuilt_after_resize() {
    let model = FrameModel {
        tabs: vec![
            "a-very-long-tab-title".into(),
            "another-long-tab-title".into(),
        ],
        active_tab: 0,
        ..Default::default()
    };
    let wide = layout::compute(80, 24, false, false);
    let narrow = layout::compute(20, 24, false, false);
    assert_ne!(wide.center_tabs.cols, narrow.center_tabs.cols);

    let mut wide_actions = None;
    for strip in [wide.center_tabs, narrow.center_tabs] {
        let mut surface = Surface::new(strip.x + strip.cols, strip.y + strip.rows);
        draw_center_tabs(&mut surface, strip, &model);
        let painted = surface.screen_chars_to_string();
        let chips = strip_chip_layout(&model, strip);
        let row: Vec<char> = painted
            .lines()
            .nth(strip.y)
            .unwrap_or_default()
            .chars()
            .collect();
        let mut expected = vec![None; strip.cols];
        for chip in &chips {
            let displayed = if chip.tab_index.is_some() {
                format!(" {} ", chip.text)
            } else {
                chip.text.clone()
            };
            assert_eq!(
                row.get(chip.x..chip.x + chip.width)
                    .map(|cells| cells.iter().collect::<String>())
                    .as_deref(),
                Some(displayed.as_str()),
                "resized paint at {}..{}",
                chip.x,
                chip.x + chip.width
            );
            let action = chip.tab_index.map_or_else(
                || {
                    crate::element::ElementAction::TabOverflow(
                        chip.overflow_target.unwrap_or(model.active_tab),
                    )
                },
                crate::element::ElementAction::SelectTab,
            );
            expected[chip.x - strip.x..chip.x - strip.x + chip.width].fill(Some(action));
        }
        if strip.cols == narrow.center_tabs.cols {
            assert!(chips.iter().any(|chip| chip.overflow_target.is_some()));
        }
        for (offset, action) in expected.iter().enumerate() {
            let x = strip.x + offset;
            assert_eq!(
                center_tab_action(&model, strip, x, strip.y),
                action.clone(),
                "x={x}"
            );
        }
        for y in [strip.y.saturating_sub(1), strip.y + strip.rows] {
            for x in strip.x..strip.x + strip.cols {
                assert_eq!(center_tab_action(&model, strip, x, y), None, "x={x}, y={y}");
            }
        }
        if strip.cols == wide.center_tabs.cols {
            wide_actions = Some((strip.x, expected));
        } else if let Some((previous_x, previous)) = &wide_actions {
            let start = strip.x.max(*previous_x);
            let end = (strip.x + strip.cols).min(*previous_x + previous.len());
            let changed = (start..end)
                .find(|x| previous[*x - *previous_x] != expected[*x - strip.x])
                .expect("resize changes a tab action within the narrow strip");
            assert_eq!(
                center_tab_action(&model, strip, changed, strip.y),
                expected[changed - strip.x]
            );
        }
    }
}

#[test]
fn tab_layout_keeps_full_titles_when_everything_fits() {
    let titles = vec!["editor".into(), "shell".into()];
    let chips = layout_tab_chips(&titles, 0, 17);
    assert_eq!(
        chips
            .iter()
            .map(|chip| chip.text.as_str())
            .collect::<Vec<_>>(),
        ["editor", "shell"]
    );
    assert!(chips.iter().all(|chip| chip.tab_index.is_some()));
}

#[test]
fn tab_layout_shrinks_longest_titles_first_and_stops_at_minimum_width() {
    let titles = vec!["thunderbird-mail-bridge".into(), "short-tab-name".into()];
    let chips = layout_tab_chips(&titles, 1, 36);
    assert!(
        UnicodeWidthStr::width(chips[0].text.as_str()) < UnicodeWidthStr::width(titles[0].as_str())
    );
    assert_eq!(chips[1].text, titles[1]);

    let long_titles = vec!["abcdefghijklmnopqrst".into(), "zyxwvutsrqponmlkjihg".into()];
    let minimum = layout_tab_chips(&long_titles, 0, 21);
    assert_eq!(
        UnicodeWidthStr::width(minimum[0].text.as_str()),
        TAB_TITLE_MIN_CELLS
    );
    assert_eq!(
        UnicodeWidthStr::width(minimum[1].text.as_str()),
        TAB_TITLE_MIN_CELLS
    );
}

#[test]
fn tab_layout_keeps_shortened_titles_distinguishable() {
    let titles = vec![
        "abcdefghij".into(),
        "sameXendz".into(),
        "sameYendz".into(),
        "same…ndz".into(),
    ];
    let chips = layout_tab_chips(&titles, 0, 46);
    assert_eq!(chips.len(), 4);
    assert_ne!(chips[1].text, chips[3].text);
    assert_ne!(chips[2].text, chips[3].text);
    assert!(UnicodeWidthStr::width(chips[0].text.as_str()) < 10);
}

#[test]
fn tab_layout_uses_active_shrink_when_inactive_shortening_collides() {
    let titles = vec!["abcdefghij".into(), "sameXendz".into(), "same…ndz".into()];
    let chips = layout_tab_chips(&titles, 0, 34);
    assert_eq!(chips.len(), 3);
    assert!(
        UnicodeWidthStr::width(chips[0].text.as_str()) < UnicodeWidthStr::width(titles[0].as_str())
    );
    assert_eq!(chips[1].text, "sameXendz");
    assert_eq!(chips[2].text, "same…ndz");
}

#[test]
fn tab_layout_window_keeps_shortened_titles_distinguishable() {
    let titles = vec![
        "sameXendz".into(),
        "same…ndz".into(),
        "abcdefghijk".into(),
        "mnopqrstuvw".into(),
    ];
    let chips = layout_tab_chips(&titles, 2, 36);
    let visible = chips
        .iter()
        .filter(|chip| chip.tab_index.is_some())
        .map(|chip| chip.text.as_str())
        .collect::<Vec<_>>();
    assert!(
        visible
            .iter()
            .enumerate()
            .all(|(index, label)| { visible.iter().skip(index + 1).all(|other| label != other) })
    );
    assert!(chips.iter().any(|chip| chip.tab_index == Some(2)));
    assert!(chips.iter().all(|chip| chip.x + chip.width <= 36));
}

#[test]
fn tab_layout_restores_full_active_title_when_window_controls_fit() {
    let titles = vec!["abcdefghijk".into(), "abcdefgh".into(), "ijklmnop".into()];
    let chips = layout_tab_chips(&titles, 0, 16);
    let active = chips.iter().find(|chip| chip.tab_index == Some(0)).unwrap();
    assert_eq!(active.text, titles[0]);
    assert!(chips.iter().any(|chip| chip.overflow_target.is_some()));
}

#[test]
fn tab_layout_window_keeps_active_tab_visible_past_the_right_edge() {
    let titles = (0..6)
        .map(|i| format!("long-tab-title-{i}"))
        .collect::<Vec<_>>();
    let chips = layout_tab_chips(&titles, 5, 24);
    assert!(chips.iter().any(|chip| chip.tab_index == Some(5)));
    assert!(
        chips
            .iter()
            .any(|chip| chip.tab_index.is_none() && chip.text.starts_with('‹'))
    );
}

#[test]
fn tab_layout_reports_hidden_counts_on_both_sides_of_active_window() {
    let titles = (0..7)
        .map(|i| format!("long-tab-title-{i}"))
        .collect::<Vec<_>>();
    let chips = layout_tab_chips(&titles, 3, 24);
    assert!(chips.iter().any(|chip| chip.text == "+5"));
    assert!(chips.iter().any(|chip| chip.tab_index == Some(2)));
    assert!(chips.iter().any(|chip| chip.tab_index == Some(3)));

    let chips = layout_tab_chips(&titles, 3, 27);
    assert!(chips.iter().any(|chip| chip.text == "‹2"));
    assert!(chips.iter().any(|chip| chip.text == "3›"));
    assert!(chips.iter().any(|chip| chip.tab_index == Some(2)));
    assert!(chips.iter().any(|chip| chip.tab_index == Some(3)));
    assert_eq!(
        chips
            .iter()
            .find(|chip| chip.text == "‹2")
            .unwrap()
            .overflow_target,
        Some(1)
    );
    assert_eq!(
        chips
            .iter()
            .find(|chip| chip.text == "3›")
            .unwrap()
            .overflow_target,
        Some(4)
    );
    let picker_chips = layout_tab_chips(&titles[..5], 2, 27);
    let before = picker_chips.iter().find(|chip| chip.text == "‹1").unwrap();
    let after = picker_chips.iter().find(|chip| chip.text == "2›").unwrap();
    assert_eq!(before.overflow_target, Some(0));
    assert_eq!(after.overflow_target, Some(3));
    assert!(picker_chips.iter().any(|chip| chip.tab_index == Some(2)));
    assert_eq!(
        picker_chips.last().unwrap().x + picker_chips.last().unwrap().width,
        27
    );
}

#[test]
fn tab_layout_measures_cjk_and_emoji_by_terminal_cells() {
    let titles = vec!["界面🙂工作台-remote".into(), "日本語-🚀-terminal".into()];
    let chips = layout_tab_chips(&titles, 1, 28);
    assert!(chips.iter().all(|chip| chip.width <= 28));
    assert!(chips.iter().all(|chip| chip.x + chip.width <= 28));
    assert!(chips.iter().any(|chip| chip.text.contains('…')));
}

#[test]
fn tab_layout_overflow_widths_use_actual_cells_and_keep_emoji_graphemes() {
    let titles = vec!["界界界界界界界界界".into(), "👩‍💻abcdefghijk".into()];
    let chips = layout_tab_chips(&titles, 1, 13);
    assert!(chips.iter().all(|chip| chip.x + chip.width <= 13));
    let emoji = chips.iter().find(|chip| chip.tab_index == Some(1)).unwrap();
    assert!(emoji.text.contains("👩‍💻"), "{:?}", emoji.text);
    assert_eq!(
        emoji.width,
        UnicodeWidthStr::width(emoji.text.as_str()) + if emoji.padded { 2 } else { 0 }
    );
}

#[test]
fn tab_layout_handles_a_very_long_untrusted_title_on_a_narrow_strip() {
    let title = format!("{}tail", "x".repeat(65_536));
    let chips = layout_tab_chips(std::slice::from_ref(&title), 0, 12);
    assert_eq!(chips.len(), 1);
    assert!(chips[0].width <= 12);
    assert_ne!(chips[0].text, title);
}

#[test]
fn tab_layout_counts_every_overflow_gap_and_uses_compact_narrow_fallback() {
    let titles = vec![
        "abcdefghijk".into(),
        "mnopqrstuvw".into(),
        "xyzabcdefghi".into(),
    ];
    let thirteen = layout_tab_chips(&titles, 1, 13);
    assert!(thirteen.iter().any(|chip| chip.overflow_target.is_some()));
    let combined = thirteen.iter().find(|chip| chip.text == "+2").unwrap();
    assert_eq!(combined.width, 2);
    let active = thirteen
        .iter()
        .find(|chip| chip.tab_index == Some(1))
        .unwrap();
    assert_ne!(active.text, titles[1]);
    assert!(thirteen.last().unwrap().x + thirteen.last().unwrap().width <= 13);

    let twelve = layout_tab_chips(&titles, 1, 12);
    assert!(twelve.iter().any(|chip| chip.tab_index == Some(1)));
    assert!(twelve.iter().any(|chip| chip.text == "+2"));
    let active = twelve
        .iter()
        .find(|chip| chip.tab_index == Some(1))
        .unwrap();
    assert_eq!(UnicodeWidthStr::width(active.text.as_str()), 7);
    assert!(twelve.last().unwrap().x + twelve.last().unwrap().width <= 12);

    let one = layout_tab_chips(&titles, 1, 1);
    assert_eq!(one.len(), 1);
    assert_eq!(one[0].width, 1);
    assert!(!one[0].padded);
}

#[test]
fn tab_strip_keeps_long_agent_titles_and_active_chip_visible() {
    let model = FrameModel {
        tabs: vec![
            "1 Amazon Abbott settlement claim form · home".into(),
            "2 Large scanning batch monitoring".into(),
        ],
        active_tab: 1,
        ..FrameModel::default()
    };
    let wide = Rect {
        x: 0,
        y: 0,
        cols: 100,
        rows: 1,
    };
    let wide_chips = strip_chip_layout(&model, wide);
    assert_eq!(
        wide_chips
            .iter()
            .filter_map(|chip| chip.tab_index)
            .collect::<Vec<_>>(),
        vec![0, 1],
        "all registered tabs render at a wide width"
    );

    let narrow = Rect {
        x: 0,
        y: 0,
        cols: 18,
        rows: 1,
    };
    let mut surface = Surface::new(narrow.cols, narrow.rows);
    draw_center_tabs(&mut surface, narrow, &model);
    let chips = strip_chip_layout(&model, narrow);
    assert!(
        chips
            .iter()
            .any(|chip| chip.text == "+1" && chip.overflow_target == Some(0))
    );
    let active = chips
        .iter()
        .find(|chip| chip.tab_index == Some(model.active_tab))
        .unwrap();
    assert!(lines(&surface)[0].contains(active.text.as_str()));
}

#[test]
fn strip_lists_all_tabs_wide() {
    let cases = [
        (1, 40, vec!["1"]),
        (1, 80, vec!["1"]),
        (1, 120, vec!["1"]),
        (5, 40, vec!["1", "2", "3", "4", "5"]),
        (5, 80, vec!["1", "2", "3", "4", "5"]),
        (5, 120, vec!["1", "2", "3", "4", "5"]),
        (
            30,
            40,
            vec!["‹23", "24", "25", "26", "27", "28", "29", "30"],
        ),
        (
            30,
            80,
            vec![
                "‹15", "16", "17", "18", "19", "20", "21", "22", "23", "24", "25", "26", "27",
                "28", "29", "30",
            ],
        ),
        (
            30,
            120,
            vec![
                "‹6", "7", "8", "9", "10", "11", "12", "13", "14", "15", "16", "17", "18", "19",
                "20", "21", "22", "23", "24", "25", "26", "27", "28", "29", "30",
            ],
        ),
    ];
    for (count, cols, expected_chips) in cases {
        let model = FrameModel {
            tabs: (0..count).map(|index| (index + 1).to_string()).collect(),
            active_tab: count - 1,
            ..FrameModel::default()
        };
        let strip = Rect {
            x: 0,
            y: 0,
            cols,
            rows: 1,
        };
        let mut surface = Surface::new(cols, 1);
        let preset = theme::preset("light").expect("shipped theme preset");
        with_test_palette(preset.clone(), || {
            draw_center_tabs(&mut surface, strip, &model);
            let row = lines(&surface).remove(0);
            let mut expected_row = " ".to_string();
            for (index, chip) in expected_chips.iter().enumerate() {
                if index > 0 {
                    expected_row.push(' ');
                }
                if chip.starts_with('‹') || chip.starts_with('+') {
                    expected_row.push_str(chip);
                } else {
                    expected_row.push(' ');
                    expected_row.push_str(chip);
                    expected_row.push(' ');
                }
            }
            expected_row.push_str(&" ".repeat(cols.saturating_sub(expected_row.chars().count())));
            assert_eq!(row, expected_row, "{count} tabs at {cols} cols");

            let active = expected_chips.last().unwrap();
            assert!(
                row.contains(*active),
                "focused tab {active:?} missing from {row:?}"
            );
            let chips = strip_chip_layout(&model, strip);
            let active_chip = chips
                .iter()
                .find(|chip| chip.tab_index == Some(model.active_tab))
                .expect("the active tab is always painted");
            let active_bg = theme_color(&theme::blend_over(&focus_rgb(), &panel_rgb(), 0.28));
            let inactive_chip = chips.iter().find(|chip| {
                chip.tab_index
                    .is_some_and(|index| index != model.active_tab)
            });
            let cells = surface.screen_cells();
            for cell in cells[0].iter().skip(active_chip.x).take(active_chip.width) {
                assert_eq!(cell.attrs().background(), active_bg);
            }
            if let Some(inactive) = inactive_chip {
                let inactive_bg = theme_color(slot_rgb(&preset, S::Panel));
                for cell in cells[0].iter().skip(inactive.x).take(inactive.width) {
                    assert_eq!(cell.attrs().background(), inactive_bg);
                }
            }
        });
    }
}

#[test]
fn strip_overflow_shows_plus_n() {
    let model = FrameModel {
        tabs: (0..30).map(|index| format!("tab-{index}")).collect(),
        active_tab: 17,
        ..FrameModel::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 12,
        rows: 1,
    };
    let chips = strip_chip_layout(&model, strip);
    let mut surface = Surface::new(strip.cols, strip.rows);
    draw_center_tabs(&mut surface, strip, &model);

    let active = chips
        .iter()
        .find(|chip| chip.tab_index == Some(model.active_tab))
        .expect("the focused tab is painted");
    assert!(chips.iter().any(|chip| chip.text == "+29"));
    let row = lines(&surface).remove(0);
    assert!(row.contains("+29"));
    assert!(
        row.contains(active.text.as_str()),
        "focused chip missing from {row:?}"
    );
}

#[test]
fn focused_tab_never_dropped_when_narrow() {
    let model = FrameModel {
        tabs: (0..30).map(|index| format!("tab-{index}")).collect(),
        active_tab: 29,
        ..FrameModel::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 40,
        rows: 1,
    };
    let chips = strip_chip_layout(&model, strip);
    assert!(
        chips
            .iter()
            .any(|chip| chip.tab_index == Some(model.active_tab))
    );
    let mut surface = Surface::new(strip.cols, strip.rows);
    draw_center_tabs(&mut surface, strip, &model);
    let active = chips
        .iter()
        .find(|chip| chip.tab_index == Some(model.active_tab))
        .expect("the focused tab is laid out");
    assert!(lines(&surface)[0].contains(active.text.as_str()));
}

#[test]
fn strip_repaints_after_tab_added() {
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 80,
        rows: 1,
    };
    let mut surface = Surface::new(strip.cols, strip.rows);
    let mut session = crate::session::Session {
        id: "frame-refresh".into(),
        worktrees: vec![crate::session::WorktreeGroup::new(
            "app/home",
            crate::session::GroupKind::Home,
            "/tmp/app",
        )],
        active: 0,
    };
    let mut model = FrameModel::default();
    let mut sidebar = crate::run::SidebarState::default();
    crate::handlers::switch::refresh_tab_model(&mut model, &session, &mut sidebar);
    draw_center_tabs(&mut surface, strip, &model);
    let initial = lines(&surface).remove(0);

    session.active_group_mut().unwrap().add_tab();
    session.active_tab_mut().unwrap().title = "agent task".into();
    crate::handlers::switch::refresh_tab_model(&mut model, &session, &mut sidebar);
    draw_center_tabs(&mut surface, strip, &model);
    let added = lines(&surface).remove(0);
    assert_ne!(initial, added);
    assert!(added.contains("agent task"), "{added:?}");

    session.active_tab_mut().unwrap().title = "renamed task".into();
    crate::handlers::switch::refresh_tab_model(&mut model, &session, &mut sidebar);
    draw_center_tabs(&mut surface, strip, &model);
    let renamed = lines(&surface).remove(0);
    assert_ne!(added, renamed);
    assert!(renamed.contains("renamed task"), "{renamed:?}");
}

#[test]
fn a_long_worktree_label_yields_cells_to_the_active_tab() {
    let model = FrameModel {
        worktree: format!(
            "{}/{}",
            "long-workspace-name".repeat(4),
            "long-worktree-name".repeat(4)
        ),
        tabs: vec!["1 agent task".into()],
        active_tab: 0,
        ..FrameModel::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 24,
        rows: 1,
    };
    let chips = strip_chip_layout(&model, strip);
    assert!(chips.iter().any(|chip| chip.tab_index == Some(0)));
    assert!(chips.last().unwrap().x + chips.last().unwrap().width <= strip_chip_end(&model, strip));
    let mut surface = Surface::new(strip.cols, strip.rows);
    draw_center_tabs(&mut surface, strip, &model);
    assert!(lines(&surface)[0].contains("1 agent task"));
}

#[test]
fn tab_layout_overflow_fit_and_position_share_the_exact_gap_budget() {
    let titles = vec![
        "abcdefghijk".into(),
        "mnopqrstuvw".into(),
        "xyzabcdefghi".into(),
    ];
    let at_boundary = layout_tab_chips(&titles, 0, 24);
    assert_eq!(at_boundary.len(), 3);
    assert_eq!(
        at_boundary.last().unwrap().x + at_boundary.last().unwrap().width,
        24
    );
    let one_short = layout_tab_chips(&titles, 0, 23);
    assert!(one_short.last().unwrap().x + one_short.last().unwrap().width <= 23);
}

#[test]
fn tab_overflow_controls_are_actionable_and_respect_reserved_boundaries() {
    use crate::session::{GroupKind, Session, Tab, WorktreeGroup};

    let model = FrameModel {
        tabs: (0..6).map(|i| format!("long-title-{i}")).collect(),
        active_tab: 3,
        pins: vec![crate::pins::PinChip {
            index: 1,
            glyph: 'P',
            label: "pin".into(),
        }],
        ..FrameModel::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 48,
        rows: 1,
    };
    let chips = strip_chip_layout(&model, strip);
    let control = chips
        .iter()
        .find(|chip| chip.overflow_target.is_some())
        .unwrap();
    assert_eq!(
        center_tab_action(&model, strip, control.x, strip.y),
        Some(crate::element::ElementAction::TabOverflow(
            control.overflow_target.unwrap()
        ))
    );
    let mut group = WorktreeGroup::new("app/home", GroupKind::Home, "/repo");
    group.tabs = (0..6)
        .map(|pane| {
            let mut tab = Tab::new("tab");
            tab.center = crate::center::CenterTree::Leaf(pane);
            tab.focused_pane = pane;
            tab
        })
        .collect();
    let session = Session {
        id: "/repo".into(),
        worktrees: vec![group],
        active: 0,
    };
    assert!(
        begin_tab_lift(&session, &model, strip, control.x, strip.y, true).is_none(),
        "overflow controls must not arm a tab drag"
    );
    assert_eq!(
        center_tab_action(&model, strip, strip_chip_end(&model, strip), strip.y),
        None
    );
    assert_eq!(
        pin_chip_hit(&model, strip, pin_chips_start(&model, strip)),
        Some(1)
    );
    assert_eq!(
        center_tab_wheel_target(
            &model,
            strip,
            strip_chip_end(&model, strip),
            strip.y,
            false,
            1
        ),
        None,
        "wheel routing stops before the env and pin cells"
    );
    assert_eq!(
        center_tab_wheel_target(&model, strip, control.x, strip.y, false, 2),
        Some(5)
    );
}

#[test]
fn tab_hover_input_resolves_abbreviated_chip_to_full_title() {
    let model = FrameModel {
        tabs: vec![
            "flash-openwrt-cudy-tr3000".into(),
            "thunderbird-mail-bridge".into(),
        ],
        active_tab: 1,
        ..FrameModel::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 30,
        rows: 1,
    };
    let chip = strip_chip_layout(&model, strip)
        .into_iter()
        .find(|chip| chip.tab_index == Some(1))
        .unwrap();
    assert_ne!(chip.text, model.tabs[1]);
    assert_eq!(
        center_tab_hover_title(&model, strip, chip.x, strip.y),
        Some(model.tabs[1].as_str())
    );
    assert_eq!(
        center_tab_hover_title(&model, strip, strip_chip_end(&model, strip), strip.y),
        None
    );
}

#[test]
fn tab_hover_status_tracks_entries_movements_and_exit_without_clobbering_status() {
    let mut status = "saved status".to_string();
    let mut hover = TabHoverState::default();
    assert!(hover.update(&mut status, Some("long full title")));
    assert_eq!(status, "long full title");
    assert!(hover.update(&mut status, Some("another title")));
    assert_eq!(status, "another title");
    assert!(hover.update(&mut status, None));
    assert_eq!(status, "saved status");

    hover.update(&mut status, Some("long full title"));
    status = "unrelated update".into();
    hover.update(&mut status, None);
    assert_eq!(status, "unrelated update");
}

#[test]
fn tab_paint_hit_testing_and_drag_spans_share_the_abbreviated_layout() {
    let model = FrameModel {
        tabs: vec![
            "flash-openwrt-cudy-tr3000".into(),
            "thunderbird-mail-bridge".into(),
        ],
        active_tab: 1,
        ..FrameModel::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 36,
        rows: 1,
    };
    let mut surface = Surface::new(strip.cols, strip.rows);
    draw_center_tabs(&mut surface, strip, &model);
    let painted = lines(&surface).remove(0);
    let chips = strip_chip_layout(&model, strip);
    let tab_spans = strip_chip_spans(&model, strip);

    assert!(chips.iter().any(|chip| chip.text.contains('…')));
    assert!(
        chips
            .last()
            .is_some_and(|chip| chip.x + chip.width <= strip_chip_end(&model, strip))
    );
    assert_eq!(
        tab_spans.len(),
        chips.iter().filter(|chip| chip.tab_index.is_some()).count()
    );
    for (x, width, index) in tab_spans {
        assert_eq!(center_tab_hit(&model, strip, x), Some(index));
        let chip = chips
            .iter()
            .find(|chip| chip.tab_index == Some(index))
            .unwrap();
        assert_eq!(chip.width, width);
        let rendered: String = painted.chars().skip(x).take(width).collect();
        assert_eq!(rendered, format!(" {} ", chip.text));
    }
    draw_center_tab_drag_feedback(&mut surface, strip, &model, 0, Some(1));
    let dragged = lines(&surface).remove(0);
    assert!(dragged.contains(chips[0].text.as_str()));
}

#[test]
fn center_tab_insertion_hit_testing_covers_edges_gaps_and_outside() {
    let model = FrameModel {
        tabs: vec!["1".into(), "2".into(), "3".into()],
        ..Default::default()
    };
    let strip = Rect {
        x: 4,
        y: 1,
        cols: 60,
        rows: 1,
    };
    let spans = strip_chip_spans(&model, strip);
    let first_midpoint = spans[0].0 + spans[0].1 / 2;
    let second_midpoint = spans[1].0 + spans[1].1 / 2;
    let after_last = spans[2].0 + spans[2].1 + 1;

    assert_eq!(center_tab_insertion_index(&model, strip, strip.x), Some(0));
    assert_eq!(
        center_tab_insertion_index(&model, strip, first_midpoint),
        Some(1)
    );
    assert_eq!(
        center_tab_insertion_index(&model, strip, second_midpoint),
        Some(2)
    );
    assert_eq!(
        center_tab_insertion_index(&model, strip, after_last),
        Some(3)
    );
    assert_eq!(
        center_tab_insertion_index(&model, strip, strip.x + strip.cols),
        None
    );
}

#[test]
fn center_tab_insertion_includes_clipped_tabs_and_reserved_strip_columns() {
    let model = FrameModel {
        tabs: vec!["1".into(), "2".into(), "3".into()],
        ..Default::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 11,
        rows: 1,
    };
    let spans = strip_chip_spans(&model, strip);
    assert_eq!(
        spans.len(),
        2,
        "window includes two tabs and a trailing count chip"
    );
    assert_eq!(center_tab_insertion_index(&model, strip, 0), Some(0));
    assert_eq!(center_tab_insertion_index(&model, strip, 10), Some(3));

    let reserved = FrameModel {
        pins: vec![crate::pins::PinChip {
            index: 1,
            glyph: 'P',
            label: "pin".into(),
        }],
        ..model
    };
    let reserved_strip = Rect {
        x: 0,
        y: 0,
        cols: 40,
        rows: 1,
    };
    assert_eq!(
        center_tab_insertion_index(
            &reserved,
            reserved_strip,
            reserved_strip.x + reserved_strip.cols - 1,
        ),
        Some(3),
        "reserved pin columns remain inside the strip's end drop slot"
    );
    let pin_x = (reserved_strip.x..reserved_strip.x + reserved_strip.cols)
        .find(|x| pin_chip_hit(&reserved, reserved_strip, *x) == Some(1))
        .expect("pin chip has a hit cell");
    assert_eq!(pin_chip_hit(&reserved, reserved_strip, pin_x), Some(1));
}

#[test]
fn windowed_tab_drag_preserves_absolute_end_drop_slots_and_reorders() {
    use crate::session::{GroupKind, Session, Tab, WorktreeGroup};

    let make_session = || {
        let mut group = WorktreeGroup::new("app/home", GroupKind::Home, "/repo");
        group.tabs = [10, 20, 30]
            .into_iter()
            .map(|pane| {
                let mut tab = Tab::new("custom title");
                tab.center = crate::center::CenterTree::Leaf(pane);
                tab.focused_pane = pane;
                tab
            })
            .collect();
        Session {
            id: "/repo".into(),
            worktrees: vec![group],
            active: 0,
        }
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 14,
        rows: 1,
    };

    let model = FrameModel {
        tabs: vec![
            "long-title-0".into(),
            "long-title-1".into(),
            "long-title-2".into(),
        ],
        active_tab: 2,
        ..FrameModel::default()
    };
    let spans = strip_chip_spans(&model, strip);
    assert_eq!(spans[0].2, 2, "window hides the prefix");
    assert_eq!(center_tab_insertion_index(&model, strip, 0), Some(0));
    let mut session = make_session();
    session.worktrees[0].active_tab = 2;
    let press = termwiz::input::MouseButtons::from(termwiz::escape::csi::MouseButton::Button1Press);
    let lift =
        begin_tab_lift_from_mouse_report(&session, &model, strip, spans[0].0, strip.y, &press)
            .unwrap();
    let mut surface = Surface::new(strip.cols, 1);
    draw_center_tabs(&mut surface, strip, &model);
    draw_center_tab_drag_feedback(&mut surface, strip, &model, 2, Some(0));
    assert!(lines(&surface)[0].contains(crate::caps::active_glyphs().box_v));
    assert_eq!(
        release_tab_lift(&mut session, &model, strip, lift, 0, strip.y, true),
        TabLiftRelease::Moved
    );
    assert_eq!(
        session.worktrees[0]
            .tabs
            .iter()
            .map(|tab| tab.focused_pane)
            .collect::<Vec<_>>(),
        [30, 10, 20]
    );

    let model = FrameModel {
        active_tab: 0,
        ..model
    };
    let spans = strip_chip_spans(&model, strip);
    assert_eq!(
        center_tab_insertion_index(&model, strip, strip.cols - 1),
        Some(3)
    );
    let mut session = make_session();
    let lift = begin_tab_lift(&session, &model, strip, spans[0].0, strip.y, true).unwrap();
    assert_eq!(
        release_tab_lift(
            &mut session,
            &model,
            strip,
            lift,
            strip.cols - 1,
            strip.y,
            true
        ),
        TabLiftRelease::Moved
    );
    assert_eq!(
        session.worktrees[0]
            .tabs
            .iter()
            .map(|tab| tab.focused_pane)
            .collect::<Vec<_>>(),
        [20, 30, 10]
    );
}

#[test]
fn canceled_tab_lift_discards_held_motion_through_release() {
    let mut discard_until_release = true;
    let mut mouse_left_down = true;

    assert!(discard_cancelled_tab_lift_event(
        &mut discard_until_release,
        &mut mouse_left_down,
        true,
    ));
    assert!(discard_until_release && mouse_left_down);
    assert!(discard_cancelled_tab_lift_event(
        &mut discard_until_release,
        &mut mouse_left_down,
        false,
    ));
    assert!(!discard_until_release && !mouse_left_down);
    assert!(!discard_cancelled_tab_lift_event(
        &mut discard_until_release,
        &mut mouse_left_down,
        true,
    ));
}

#[test]
fn clearing_a_tab_drag_hint_preserves_other_status_messages() {
    let mut unrelated = "pane saved".to_string();
    clear_tab_drag_hint(&mut unrelated);
    assert_eq!(unrelated, "pane saved");

    let mut hint = "release to move tab · Esc cancels".to_string();
    clear_tab_drag_hint(&mut hint);
    assert!(hint.is_empty());
}

#[test]
fn center_tab_click_requires_release_on_the_press_cell_without_motion() {
    assert_eq!(center_tab_click_target(2, 11, 4, 11, 4, false), Some(2));
    assert_eq!(center_tab_click_target(2, 11, 4, 12, 4, false), None);
    assert_eq!(center_tab_click_target(2, 11, 4, 11, 4, true), None);
}

#[test]
fn center_tab_drag_feedback_renders_lift_and_insertion_marker() {
    let model = FrameModel {
        tabs: vec!["1".into(), "2".into()],
        active_tab: 0,
        ..Default::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 40,
        rows: 1,
    };
    let spans = strip_chip_spans(&model, strip);
    let mut surface = Surface::new(40, 1);
    draw_center_tabs(&mut surface, strip, &model);
    draw_center_tab_drag_feedback(&mut surface, strip, &model, 0, Some(2));

    let row = &lines(&surface)[0];
    assert!(row.contains(crate::caps::active_glyphs().box_v), "{row:?}");
    assert_eq!(
        surface.screen_cells()[0][spans[0].0].attrs().background(),
        theme_color(model.accent_or_default())
    );
}

#[test]
fn center_tab_drag_feedback_keeps_lift_outside_and_places_exact_fit_end_marker() {
    let model = FrameModel {
        tabs: vec!["1".into(), "2".into()],
        ..Default::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 8,
        rows: 1,
    };
    let spans = strip_chip_spans(&model, strip);
    assert_eq!(spans.len(), 2);
    assert_eq!(spans[1].0 + spans[1].1, strip_chip_end(&model, strip));

    let mut surface = Surface::new(strip.cols, 1);
    draw_center_tabs(&mut surface, strip, &model);
    draw_center_tab_drag_feedback(&mut surface, strip, &model, 0, Some(2));
    assert_eq!(
        lines(&surface)[0]
            .chars()
            .nth(strip_chip_end(&model, strip) - 1),
        crate::caps::active_glyphs().box_v.chars().next()
    );

    let mut outside = Surface::new(strip.cols, 1);
    draw_center_tabs(&mut outside, strip, &model);
    draw_center_tab_drag_feedback(&mut outside, strip, &model, 0, None);
    assert_eq!(
        outside.screen_cells()[0][spans[0].0].attrs().background(),
        theme_color(model.accent_or_default())
    );
    let outside_row = lines(&outside);
    assert!(!outside_row[0].contains(crate::caps::active_glyphs().box_v));
}

#[test]
fn tab_drag_production_press_release_moves_tab_to_end() {
    use crate::session::{GroupKind, Session, Tab, WorktreeGroup};

    let model = FrameModel {
        tabs: vec!["A".into(), "B".into(), "C".into()],
        ..Default::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 50,
        rows: 1,
    };
    let spans = strip_chip_spans(&model, strip);
    let after_last = spans[2].0 + spans[2].1 + 1;
    let mut group = WorktreeGroup::new("app/home", GroupKind::Home, "/repo");
    group.tabs = vec![10, 20, 30]
        .into_iter()
        .map(|pane| {
            let mut tab = Tab::new("custom title");
            tab.center = crate::center::CenterTree::Leaf(pane);
            tab.focused_pane = pane;
            tab
        })
        .collect();
    let mut session = Session {
        id: "/repo".into(),
        worktrees: vec![group],
        active: 0,
    };

    let press = termwiz::input::MouseButtons::from(termwiz::escape::csi::MouseButton::Button1Press);
    let lift =
        begin_tab_lift_from_mouse_report(&session, &model, strip, spans[0].0, strip.y, &press)
            .unwrap();
    assert_eq!(
        session.worktrees[0].active_tab, 0,
        "press does not switch tabs"
    );
    assert_eq!(
        release_tab_lift(
            &mut session,
            &model,
            strip,
            lift,
            after_last,
            strip.y + 1,
            true
        ),
        TabLiftRelease::Cancelled
    );
    assert_eq!(session.worktrees[0].tabs[0].focused_pane, 10);
    assert_eq!(
        release_tab_lift(&mut session, &model, strip, lift, after_last, strip.y, true),
        TabLiftRelease::Moved
    );
    let panes: Vec<u32> = session.worktrees[0]
        .tabs
        .iter()
        .map(|tab| tab.focused_pane)
        .collect();
    assert_eq!(panes, [20, 30, 10]);
    assert_eq!(session.worktrees[0].active_tab, 2);
}

#[test]
fn tab_lift_mouse_reports_keep_press_motion_release_identity() {
    use termwiz::escape::csi::MouseButton;
    use termwiz::input::MouseButtons;

    let press = MouseButtons::from(MouseButton::Button1Press);
    let motion = MouseButtons::from(MouseButton::None);
    let release = MouseButtons::from(MouseButton::Button1Release);
    let other_press = MouseButtons::from(MouseButton::Button3Press);

    assert!(press.contains(MouseButtons::PRESS | MouseButtons::LEFT));
    assert!(motion.is_empty());
    assert!(is_tab_lift_release_report(&release));
    assert!(!is_tab_lift_release_report(&other_press));
}

#[test]
fn tab_drag_cancels_when_the_tab_layout_changes() {
    use crate::session::{GroupKind, Session, Tab, WorktreeGroup};

    let mut model = FrameModel {
        tabs: vec!["A".into(), "B".into(), "C".into()],
        ..Default::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 50,
        rows: 1,
    };
    let spans = strip_chip_spans(&model, strip);
    let mut group = WorktreeGroup::new("app/home", GroupKind::Home, "/repo");
    group.tabs = vec![10, 20, 30]
        .into_iter()
        .map(|pane| {
            let mut tab = Tab::new("custom title");
            tab.center = crate::center::CenterTree::Leaf(pane);
            tab.focused_pane = pane;
            tab
        })
        .collect();
    let mut session = Session {
        id: "/repo".into(),
        worktrees: vec![group],
        active: 0,
    };

    let lift = begin_tab_lift(&session, &model, strip, spans[0].0, strip.y, true).unwrap();
    let mut pending_lift = Some(lift);
    session.worktrees[0].active_tab = 2;
    let _closed = session.close_active_tab();
    model.tabs = vec!["A".into(), "B".into()];
    let refreshed_spans = strip_chip_spans(&model, strip);
    let refreshed_last = refreshed_spans[1].0 + refreshed_spans[1].1 - 1;
    let mut status = "release to move tab · Esc cancels".to_owned();
    assert!(cancel_tab_lift_on_transition(
        &mut pending_lift,
        &mut status
    ));
    assert!(pending_lift.is_none());
    assert!(status.is_empty());
    assert_eq!(
        release_tab_lift(
            &mut session,
            &model,
            strip,
            lift,
            refreshed_last,
            strip.y,
            true
        ),
        TabLiftRelease::Cancelled
    );
    assert_eq!(
        session.worktrees[0]
            .tabs
            .iter()
            .map(|tab| tab.focused_pane)
            .collect::<Vec<_>>(),
        [10, 20]
    );

    model.tabs = vec!["A".into(), "B".into(), "C".into()];
    let spans = strip_chip_spans(&model, strip);
    let after_last = spans[2].0 + spans[2].1 + 1;
    let mut group = WorktreeGroup::new("app/home", GroupKind::Home, "/repo");
    group.tabs = vec![10, 20, 30]
        .into_iter()
        .map(|pane| {
            let mut tab = Tab::new("custom title");
            tab.center = crate::center::CenterTree::Leaf(pane);
            tab.focused_pane = pane;
            tab
        })
        .collect();
    let mut session = Session {
        id: "/repo".into(),
        worktrees: vec![group],
        active: 0,
    };
    let lift = begin_tab_lift(&session, &model, strip, spans[0].0, strip.y, true).unwrap();
    session.worktrees[0].add_tab();
    assert_eq!(
        release_tab_lift(&mut session, &model, strip, lift, after_last, strip.y, true),
        TabLiftRelease::Cancelled
    );
    assert_eq!(session.worktrees[0].tabs.len(), 4);
}

#[test]
fn tab_drag_requires_a_real_press_and_cancels_when_stale() {
    use crate::session::{GroupKind, Session, Tab, WorktreeGroup};

    let model = FrameModel {
        tabs: vec!["A".into(), "B".into(), "C".into()],
        ..Default::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 50,
        rows: 1,
    };
    let spans = strip_chip_spans(&model, strip);
    let mut group = WorktreeGroup::new("app/home", GroupKind::Home, "/repo");
    group.tabs = vec![10, 20, 30]
        .into_iter()
        .map(|pane| {
            let mut tab = Tab::new("custom title");
            tab.center = crate::center::CenterTree::Leaf(pane);
            tab.focused_pane = pane;
            tab
        })
        .collect();
    let mut session = Session {
        id: "/repo".into(),
        worktrees: vec![group],
        active: 0,
    };

    assert!(begin_tab_lift(&session, &model, strip, spans[0].0, strip.y, false).is_none());
    let lift = begin_tab_lift(&session, &model, strip, spans[0].0, strip.y, true).unwrap();
    assert_eq!(
        release_tab_lift(
            &mut session,
            &model,
            strip,
            lift,
            spans[2].0,
            strip.y,
            false
        ),
        TabLiftRelease::Cancelled
    );
    assert_eq!(
        session.worktrees[0]
            .tabs
            .iter()
            .map(|tab| tab.focused_pane)
            .collect::<Vec<_>>(),
        [10, 20, 30]
    );

    let mut stale = begin_tab_lift(&session, &model, strip, spans[0].0, strip.y, true).unwrap();
    let now = std::time::Instant::now();
    stale.last_motion_at = now.checked_sub(std::time::Duration::from_secs(4)).unwrap();
    assert!(tab_lift_is_stale(stale, now));
    assert_eq!(
        release_tab_lift(
            &mut session,
            &model,
            strip,
            stale,
            spans[2].0,
            strip.y,
            true
        ),
        TabLiftRelease::Cancelled
    );
    assert_eq!(
        session.worktrees[0]
            .tabs
            .iter()
            .map(|tab| tab.focused_pane)
            .collect::<Vec<_>>(),
        [10, 20, 30]
    );
}

#[test]
fn tab_lift_idle_deadline_expires_without_mouse_input_and_motion_extends_it() {
    use crate::session::{GroupKind, Session, Tab, WorktreeGroup};

    let model = FrameModel {
        tabs: vec!["A".into(), "B".into(), "C".into()],
        ..Default::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 50,
        rows: 1,
    };
    let spans = strip_chip_spans(&model, strip);
    let mut group = WorktreeGroup::new("app/home", GroupKind::Home, "/repo");
    group.tabs = vec![10, 20, 30]
        .into_iter()
        .map(|pane| {
            let mut tab = Tab::new("custom title");
            tab.center = crate::center::CenterTree::Leaf(pane);
            tab.focused_pane = pane;
            tab
        })
        .collect();
    let session = Session {
        id: "/repo".into(),
        worktrees: vec![group],
        active: 0,
    };

    let now = std::time::Instant::now();
    let mut lift = begin_tab_lift(&session, &model, strip, spans[0].0, strip.y, true).unwrap();
    lift.last_motion_at = now;
    let mut pending = Some(lift);
    let old_deadline = tab_lift_deadline(lift).unwrap();
    let mut discard_until_release = true;
    let mut mouse_left_down = true;
    let mut status = "release to move tab · Esc cancels".to_owned();
    assert!(expire_tab_lift(
        &mut pending,
        &mut discard_until_release,
        &mut mouse_left_down,
        &mut status,
        old_deadline,
    ));
    assert!(pending.is_none());
    assert!(!discard_until_release && !mouse_left_down && status.is_empty());

    let mut lift = begin_tab_lift(&session, &model, strip, spans[0].0, strip.y, true).unwrap();
    lift.last_motion_at = now;
    let old_deadline = tab_lift_deadline(lift).unwrap();
    let moved_at = now + std::time::Duration::from_secs(2);
    assert!(record_tab_lift_motion(
        &mut lift, spans[1].0, strip.y, moved_at
    ));
    let extended_deadline = tab_lift_deadline(lift).unwrap();
    assert!(extended_deadline > old_deadline);
    let mut pending = Some(lift);
    let mut discard_until_release = false;
    let mut mouse_left_down = true;
    let mut status = String::new();
    assert!(!expire_tab_lift(
        &mut pending,
        &mut discard_until_release,
        &mut mouse_left_down,
        &mut status,
        old_deadline,
    ));
    assert!(pending.is_some());
}

#[test]
fn tab_drag_production_press_release_click_switches_without_reordering() {
    use crate::session::{GroupKind, Session, Tab, WorktreeGroup};

    let model = FrameModel {
        tabs: vec!["A".into(), "B".into(), "C".into()],
        ..Default::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 50,
        rows: 1,
    };
    let spans = strip_chip_spans(&model, strip);
    let mut group = WorktreeGroup::new("app/home", GroupKind::Home, "/repo");
    group.tabs = vec![10, 20, 30]
        .into_iter()
        .map(|pane| {
            let mut tab = Tab::new("custom title");
            tab.center = crate::center::CenterTree::Leaf(pane);
            tab.focused_pane = pane;
            tab
        })
        .collect();
    let mut session = Session {
        id: "/repo".into(),
        worktrees: vec![group],
        active: 0,
    };

    let x = spans[1].0;
    let press = termwiz::input::MouseButtons::from(termwiz::escape::csi::MouseButton::Button1Press);
    let lift =
        begin_tab_lift_from_mouse_report(&session, &model, strip, x, strip.y, &press).unwrap();
    assert_eq!(
        session.worktrees[0].active_tab, 0,
        "press does not switch tabs"
    );
    assert_eq!(
        release_tab_lift(&mut session, &model, strip, lift, x, strip.y, true),
        TabLiftRelease::Clicked(1)
    );
    assert_eq!(session.worktrees[0].active_tab, 1);
    assert_eq!(
        session.worktrees[0]
            .tabs
            .iter()
            .map(|tab| tab.focused_pane)
            .collect::<Vec<_>>(),
        [10, 20, 30],
        "a click preserves tab order"
    );
}

#[test]
fn tab_drag_cancels_after_switching_away_and_back_before_release() {
    use crate::session::{GroupKind, Session, Tab, WorktreeGroup};

    let model = FrameModel {
        tabs: vec!["A".into(), "B".into(), "C".into()],
        ..Default::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 50,
        rows: 1,
    };
    let spans = strip_chip_spans(&model, strip);
    let make_group = |name: &str| {
        let mut group = WorktreeGroup::new(name, GroupKind::Home, "/repo");
        group.tabs = vec![10, 20, 30]
            .into_iter()
            .map(|pane| {
                let mut tab = Tab::new("custom title");
                tab.center = crate::center::CenterTree::Leaf(pane);
                tab.focused_pane = pane;
                tab
            })
            .collect();
        group
    };
    let mut session = Session {
        id: "/repo".into(),
        worktrees: vec![make_group("app/home"), make_group("app/other")],
        active: 0,
    };
    let lift = begin_tab_lift(&session, &model, strip, spans[0].0, strip.y, true).unwrap();
    let mut pending_lift = Some(lift);
    session.active = 1;
    let mut status = String::new();
    assert!(cancel_tab_lift_on_transition(
        &mut pending_lift,
        &mut status,
    ));
    session.active = 0;

    assert!(pending_lift.is_none());
    assert_eq!(session.worktrees[0].tabs.len(), 3);
    assert!(status.is_empty());
    assert_eq!(
        session.worktrees[1]
            .tabs
            .iter()
            .map(|tab| tab.focused_pane)
            .collect::<Vec<_>>(),
        [10, 20, 30]
    );
}

#[test]
fn center_tab_spans_use_display_width_for_wide_leaf() {
    // Regression: the tab-strip cluster used chars().count() to advance past
    // the worktree label. A width-2 (CJK) leaf has char count 3 but display
    // width 6, so the chips would start 3 columns INTO the still-painted leaf
    // and overlap it. The spans must clear the leaf's real display width.
    use unicode_width::UnicodeWidthStr;
    let mut s = Surface::new(80, 1);
    let model = FrameModel {
        // ws="WS" (width 2), leaf="日本語" (chars 3, display width 6).
        worktree: "ws/日本語".into(),
        tabs: vec!["1".into()],
        active_tab: 0,
        ..Default::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 80,
        rows: 1,
    };
    draw_center_tabs(&mut s, strip, &model);
    let row = &lines(&s)[0];
    // Layout: x0=1, "WS"(2)+" ▸ "(3) => 6, leaf width 6 + 2 gap => 14. First
    // chip span starts at column 14. With the old char-count math it would have
    // been 11 (3 short), landing on top of the leaf's last glyph.
    let spans = strip_chip_spans(&model, strip);
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].0, 14, "chip clears the wide leaf's display width");
    // The painted chip does not overlap the leaf: the display column where the
    // chip is drawn is past the end of "日本語" on screen.
    let leaf_at = row.find("日本語").expect("leaf painted");
    let leaf_end_col = UnicodeWidthStr::width(&row[..leaf_at]) + 6;
    assert!(
        spans[0].0 >= leaf_end_col,
        "chip col {} must be at/after leaf end col {leaf_end_col}: {row:?}",
        spans[0].0
    );
    // Hit-testing agrees with the (corrected) draw position.
    assert_eq!(center_tab_hit(&model, strip, spans[0].0 + 1), Some(0));
    assert_eq!(
        center_tab_hit(&model, strip, 11),
        None,
        "old (wrong) column"
    );
}

#[test]
fn center_tabs_render_pin_chips_right_aligned() {
    let mut s = Surface::new(80, 1);
    let model = FrameModel {
        tabs: vec!["1".into()],
        active_tab: 0,
        pins: vec![
            crate::pins::PinChip {
                index: 1,
                label: "mail".into(),
                glyph: crate::pins::PinHealth::Running.glyph(),
            },
            crate::pins::PinChip {
                index: 2,
                label: "logs".into(),
                glyph: crate::pins::PinHealth::Stopped.glyph(),
            },
        ],
        ..Default::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 80,
        rows: 1,
    };
    draw_center_tabs(&mut s, strip, &model);
    let row = &lines(&s)[0];
    assert!(row.contains("mail"), "chip label present: {row:?}");
    assert!(row.contains("logs"));
    let spans = strip_chip_spans(&model, strip);
    assert_eq!(spans.len(), 1, "tab chip still present");
    // The pins are right of the tab chip.
    let mail_at = row.find("mail").unwrap();
    assert!(mail_at > spans[0].0, "pins render to the right of tabs");
}

#[test]
fn center_tab_hit_claims_the_gap_between_chips() {
    // Chips are laid out with one spacing column after each (`x += w + 1`),
    // which used to belong to no chip: a click there resolved to no tab and the
    // enclosing branch swallowed it. The hit span now absorbs that column, so
    // the strip has no dead cells between chips.
    let model = FrameModel {
        tabs: vec!["1".into(), "2".into()],
        active_tab: 0,
        ..Default::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 80,
        rows: 1,
    };
    let spans = strip_chip_spans(&model, strip);
    assert_eq!(spans.len(), 2);
    let gap = spans[0].0 + spans[0].1;
    assert_eq!(gap, spans[1].0 - 1, "the gap is the column before chip 1");
    // The gap resolves to the chip on its LEFT…
    assert_eq!(center_tab_hit(&model, strip, gap), Some(0));
    // …and did not swallow the next chip: spans stay non-overlapping.
    assert_eq!(center_tab_hit(&model, strip, spans[1].0), Some(1));
    // The widening is to the right only — columns before the first chip stay
    // dead for tabs.
    assert_eq!(center_tab_hit(&model, strip, spans[0].0 - 1), None);
    assert_eq!(center_tab_hit(&model, strip, 0), None);
}

#[test]
fn center_tab_hit_widening_stops_at_the_pin_strip() {
    // The widened span is clamped at the column where chips stop, so the last
    // tab can never claim the first pin's cell. Narrow strip: two pins take
    // 8 columns each, so the chips must stop at column 4 — exactly where the
    // last (only) tab chip's widened span would otherwise reach.
    let model = FrameModel {
        tabs: vec!["1".into()],
        active_tab: 0,
        pins: vec![
            crate::pins::PinChip {
                index: 1,
                label: "mail".into(),
                glyph: crate::pins::PinHealth::Running.glyph(),
            },
            crate::pins::PinChip {
                index: 2,
                label: "logs".into(),
                glyph: crate::pins::PinHealth::Stopped.glyph(),
            },
        ],
        ..Default::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 20,
        rows: 1,
    };
    let spans = strip_chip_spans(&model, strip);
    assert_eq!(spans.len(), 1);
    let gap = spans[0].0 + spans[0].1;
    // That column is the pin strip's first cell — the pin keeps it.
    assert_eq!(pin_chip_hit(&model, strip, gap), Some(1));
    assert_eq!(center_tab_hit(&model, strip, gap), None);
    // The chip itself still hits across its painted width.
    assert_eq!(center_tab_hit(&model, strip, spans[0].0), Some(0));
    assert_eq!(center_tab_hit(&model, strip, gap - 1), Some(0));
}

#[test]
fn pin_chip_hit_resolves_a_click_to_the_pin() {
    // The pins were click-dead before the element migration; now a click
    // resolves to the pin painted at that cell, read from the SAME build that
    // painted it (the hit-table drift bug is unrepresentable for pins).
    let mut s = Surface::new(80, 1);
    let model = FrameModel {
        tabs: vec!["1".into()],
        active_tab: 0,
        pins: vec![
            crate::pins::PinChip {
                index: 1,
                label: "mail".into(),
                glyph: crate::pins::PinHealth::Running.glyph(),
            },
            crate::pins::PinChip {
                index: 2,
                label: "logs".into(),
                glyph: crate::pins::PinHealth::Stopped.glyph(),
            },
        ],
        ..Default::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 80,
        rows: 1,
    };
    // Resolve the painted columns from the same render the user sees.
    draw_center_tabs(&mut s, strip, &model);
    let row = &lines(&s)[0];
    let mail_at = row.find("mail").unwrap();
    let logs_at = row.find("logs").unwrap();

    // A click on each pin's label summons that pin (1-based Alt-N index).
    assert_eq!(pin_chip_hit(&model, strip, mail_at), Some(1));
    assert_eq!(pin_chip_hit(&model, strip, logs_at), Some(2));
    // The tab / empty area on the far left hits no pin.
    assert_eq!(pin_chip_hit(&model, strip, 0), None);
    // No pins => no hit anywhere.
    let empty = FrameModel {
        tabs: vec!["1".into()],
        ..Default::default()
    };
    assert_eq!(pin_chip_hit(&empty, strip, 70), None);
}

#[test]
fn center_tabs_env_cluster_right_aligned_and_never_overlapped() {
    // A remote, sandboxed worktree: the env cluster is `(podman) [sprite]`.
    let mut s = Surface::new(80, 1);
    let model = FrameModel {
        worktree: "school/home".into(),
        tabs: vec!["1".into(), "2".into()],
        active_tab: 0,
        active_sandbox_backend: "podman".into(),
        active_placement_kind: Some("sprite".into()),
        ..Default::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 80,
        rows: 1,
    };
    draw_center_tabs(&mut s, strip, &model);
    let row = &lines(&s)[0];
    // The bug being fixed: the tab pill used to paint over the chip. Both
    // chips render intact, and the sandbox chip reads before the placement.
    assert!(row.contains("(podman)"), "backend chip intact: {row:?}");
    let backend_at = row.find("(podman)").unwrap();
    let kind_at = row.find("[sprite]").expect("placement chip intact");
    assert!(backend_at < kind_at, "reads (backend) then [kind]: {row:?}");
    // The cluster is right-aligned: it sits past all tab chips (compare in
    // char columns — the slug separator `▸` is multi-byte). The chip's char
    // column is its byte offset minus the extra bytes the `▸` contributes.
    let extra = "SCHOOL \u{25b8}".len() - "SCHOOL \u{25b8}".chars().count();
    let backend_col = backend_at - extra;
    let spans = strip_chip_spans(&model, strip);
    assert_eq!(spans.len(), 2, "both tab chips present: {row:?}");
    let last_tab_end = spans[1].0 + spans[1].1;
    assert!(
        backend_col >= last_tab_end,
        "env cluster is right of the tabs (no overlap): tab end {last_tab_end}, chip at col {backend_col}: {row:?}"
    );
}

#[test]
fn stats_cluster_drops_date_then_gpu_when_tight() {
    let parts: Vec<(String, usize)> = [
        ("cpu", 7),
        ("mem", 11),
        ("gpu", 7),
        ("net", 14),
        ("date", 10),
        ("clock", 5),
    ]
    .into_iter()
    .map(|(id, w)| (id.to_string(), w))
    .collect();
    // Plenty of room: everything survives.
    let all = fit_stats_cluster(&parts, 200);
    assert_eq!(all.len(), 6);
    // Tight: date goes first…
    let full = cluster_width(&parts, &all);
    let no_date = fit_stats_cluster(&parts, full - 1);
    assert!(!no_date.iter().any(|&i| parts[i].0 == "date"));
    assert!(no_date.iter().any(|&i| parts[i].0 == "gpu"));
    // …then gpu.
    let tighter = cluster_width(&parts, &no_date);
    let no_gpu = fit_stats_cluster(&parts, tighter - 1);
    assert!(!no_gpu.iter().any(|&i| parts[i].0 == "gpu"));
    assert!(no_gpu.iter().any(|&i| parts[i].0 == "clock"));
}

#[test]
fn stats_cluster_sheds_in_documented_order_across_widths() {
    let order = [
        "date", "weather", "fleet", "uptime", "load", "freq", "swap", "temp", "disk", "gpu",
        "battery", "net", "clock", "mem", "cpu",
    ];
    // Config order is arbitrary; shedding follows the ladder, not position.
    let parts: Vec<(String, usize)> = order
        .iter()
        .rev()
        .map(|id| (id.to_string(), 6usize))
        .collect();
    let mut last_kept = usize::MAX;
    for avail in (1..=cluster_width(&parts, &(0..parts.len()).collect::<Vec<_>>())).rev() {
        let kept = fit_stats_cluster(&parts, avail);
        assert!(kept.len() <= last_kept);
        last_kept = kept.len();
        let names: Vec<&str> = kept.iter().map(|&i| parts[i].0.as_str()).collect();
        // A widget that is still shown means every harder-to-shed one is too.
        for (rank, id) in order.iter().enumerate() {
            if names.contains(id) {
                for later in &order[rank + 1..] {
                    assert!(names.contains(later), "{later} shed before {id}: {names:?}");
                }
            }
        }
        if names.contains(&"date") {
            assert!(names.contains(&"cpu"), "{names:?}");
        }
    }
}

#[test]
fn masthead_brand_breakpoints() {
    assert_eq!(masthead_brand_cols(160), BRAND_FULL_COLS);
    assert_eq!(masthead_brand_cols(96), BRAND_FULL_COLS);
    assert_eq!(masthead_brand_cols(95), BRAND_COMPACT_COLS);
    assert_eq!(masthead_brand_cols(60), BRAND_COMPACT_COLS);
    assert_eq!(masthead_brand_cols(59), 0);
}

#[test]
fn masthead_stats_use_quiet_separators_and_threshold_colors() {
    let chrome = layout::compute(160, 10, false, false);
    let model = FrameModel {
        stats: thegn_metrics::StatsSnapshot {
            cpu_pct: Some(95),
            mem_gib: Some((10.0, 64.0)),
            ..Default::default()
        },
        bars: thegn_core::config::BarsConfig {
            top_right: vec!["cpu".into(), "mem".into()],
            ..Default::default()
        },
        ..Default::default()
    };
    let mut s = Surface::new(160, 10);
    draw_masthead(&mut s, &chrome, &model);
    let row = &lines(&s)[0];
    assert!(row.contains(" \u{00b7} "), "dot separator: {row:?}");
    assert!(
        !row.contains('\u{2502}'),
        "no heavy bar separators: {row:?}"
    );
    // 95% CPU renders in the critical (red) color.
    let pct_col = row.find("95%").unwrap();
    let pct_chars = row[..pct_col].chars().count();
    let cells = s.screen_cells();
    assert_eq!(
        cells[0][pct_chars].attrs().foreground(),
        theme_color(theme::RED),
        "critical cpu reads in red"
    );
    drop(cells);
    assert_eq!(stat_level(79), Level::Normal);
    assert_eq!(stat_level(80), Level::Warn);
    assert_eq!(stat_level(92), Level::Crit);
    assert_eq!(ratio_level(54.4, 64.0), Level::Warn);
    assert_eq!(ratio_level(10.0, 64.0), Level::Normal);
    assert_eq!(ratio_level(63.0, 64.0), Level::Crit);
    assert_eq!(ratio_level(1.0, 0.0), Level::Normal);
}

#[test]
fn strip_draws_header_label_and_glyph() {
    let mut s = Surface::new(40, 6);
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 40,
        rows: 6,
    };
    let emu = AlacrittyEmulator::new(5, 40, 100);
    let cells = vec![StripCell {
        pane: 1,
        rect: strip,
        label: "syslog".into(),
        glyph: crate::pins::PinHealth::Running.glyph(),
        focused: true,
    }];
    draw_strip(&mut s, strip, &cells, theme::TEAL, |id| {
        (id == 1).then_some(&emu as &dyn PaneEmulator)
    });
    let header = &lines(&s)[0];
    assert!(header.contains("syslog"), "header label: {header:?}");
    assert!(header.contains(crate::pins::PinHealth::Running.glyph()));
}

#[test]
fn center_tab_bar_sits_below_the_divider() {
    let chrome = layout::compute(160, 10, true, true);
    let mut s = Surface::new(160, 10);
    let model = FrameModel {
        worktree: "repo/home".into(),
        tabs: vec!["1".into(), "2".into()],
        active_tab: 0,
        ..Default::default()
    };

    draw_chrome(&mut s, &chrome, &model, &crate::panel::PanelUi::default());

    let brand_cols = masthead_brand_cols(160);
    let l = lines(&s);
    // The masthead carries only brand + stats; the worktree label and
    // chips live on the center tab bar below the divider.
    assert!(
        !l[0].contains("REPO"),
        "masthead carries no nav labels: {:?}",
        l[0]
    );
    let tabs_row = &l[chrome.center_tabs.y];
    assert!(
        tabs_row.contains("REPO \u{25b8} home"),
        "worktree label on the center tab bar: {tabs_row:?}"
    );
    // The divider rule caps the columns above the tab bar.
    assert!(
        l[chrome.divider.y].contains("\u{2500}\u{2500}\u{2500}"),
        "divider rule: {:?}",
        l[chrome.divider.y]
    );
    // The text brand occupies the masthead's brand slot.
    let brand_zone: String = l[0].chars().take(brand_cols).collect();
    assert!(
        brand_zone.contains("thegn"),
        "text brand on the masthead: {:?}",
        l[0]
    );
}

#[test]
fn full_frame_tab_chip_lands_on_the_center_tab_bar() {
    let cols = 160usize;
    let rows = 10usize;
    let chrome = layout::compute(cols, rows, true, true);
    let mut emu = AlacrittyEmulator::new(chrome.center.rows as u16, chrome.center.cols as u16, 0);
    emu.advance(b"CENTER");
    let model = FrameModel {
        worktree: "repo/home".into(),
        tabs: vec!["1".into()],
        active_tab: 0,
        ..Default::default()
    };
    let center = crate::center::CenterTree::Leaf(1);
    let mut s = Surface::new(cols, rows);

    render_tab(
        &mut s,
        &chrome,
        &center,
        1,
        &model,
        &crate::panel::PanelUi::default(),
        |id| (id == 1).then_some(&emu as &dyn PaneEmulator),
        &|_| String::new(),
        &|_| None,
    );

    let l = lines(&s);
    let spans = strip_chip_spans(&model, chrome.center_tabs);
    assert_eq!(spans.len(), 1);
    let tabs_row = &l[chrome.center_tabs.y];
    let chip: String = tabs_row.chars().skip(spans[0].0).take(spans[0].1).collect();
    assert_eq!(chip, " 1 ", "tab chip on the center tab bar: {tabs_row:?}");
    assert!(
        tabs_row.contains("REPO \u{25b8} home"),
        "worktree label beside the chips: {tabs_row:?}"
    );
}

#[test]
fn render_tab_paints_every_visible_pane() {
    use crate::center::{Branch, CenterTree, Dir};
    let cols = 160usize;
    let rows = 40usize;
    let chrome = layout::compute(cols, rows, false, false); // full-width center

    // Two side-by-side panes (ids 1 and 2).
    let center = CenterTree::Split {
        dir: Dir::Row,
        children: vec![
            Branch {
                weight: 1.0,
                child: CenterTree::Leaf(1),
            },
            Branch {
                weight: 1.0,
                child: CenterTree::Leaf(2),
            },
        ],
    };
    let half = (chrome.center.cols / 2) as u16;
    let mut left = AlacrittyEmulator::new(chrome.center.rows as u16, half, 0);
    left.advance(b"LEFTPANE");
    let mut right = AlacrittyEmulator::new(chrome.center.rows as u16, half, 0);
    right.advance(b"RIGHTPANE");

    let model = FrameModel {
        tabs: vec!["repo/home".into()],
        ..Default::default()
    };
    let mut s = Surface::new(cols, rows);
    render_tab(
        &mut s,
        &chrome,
        &center,
        1,
        &model,
        &crate::panel::PanelUi::default(),
        |id| match id {
            1 => Some(&left as &dyn PaneEmulator),
            2 => Some(&right as &dyn PaneEmulator),
            _ => None,
        },
        &|id| format!("pane-{id}"),
        &|_| None,
    );
    let text = s.screen_chars_to_string();
    assert!(text.contains("LEFTPANE"), "left pane painted");
    assert!(text.contains("RIGHTPANE"), "right pane painted");
    // Card titles ride the top border of each pane frame.
    assert!(text.contains(" pane-1 "), "embedded card title: {text:?}");
    assert!(text.contains(" pane-2 "));
}

#[test]
fn render_tab_shows_splash_when_no_live_panes() {
    let cols = 160usize;
    let rows = 40usize;
    let chrome = layout::compute(cols, rows, true, true);
    let cfg = thegn_core::config::Config::default();
    let model = FrameModel {
        worktree: "repo/home".into(),
        tabs: vec!["1".into()],
        // The splash block is registry-derived; the loop fills this each frame.
        splash_hints: crate::logotype::splash_hints(&cfg),
        ..Default::default()
    };
    let center = crate::center::CenterTree::Leaf(1);
    let mut s = Surface::new(cols, rows);
    render_tab(
        &mut s,
        &chrome,
        &center,
        1,
        &model,
        &crate::panel::PanelUi::default(),
        |_| None,
        &|_| String::new(),
        &|_| None,
    );
    let l = lines(&s);
    // The splash wordmark lands inside the center band, with chrome intact.
    let mid = &l[chrome.center.y + chrome.center.rows / 2 - 1];
    let band: String = l[chrome.center.y..chrome.center.y + chrome.center.rows]
        .iter()
        .map(|r| {
            r.chars()
                .skip(chrome.center.x)
                .take(chrome.center.cols)
                .collect::<String>()
        })
        .collect();
    let palette_chord = crate::keymap::chord_hint_for(&cfg, "palette").expect("palette binding");
    assert!(
        band.contains(&palette_chord),
        "splash hints in center: {mid:?}"
    );
    assert!(band.chars().any(|c| "▀▄█".contains(c)), "splash wordmark");
    assert!(l.join("\n").contains("WORKSPACES"), "chrome still drawn");
    // No card rings drawn around the empty center.
    assert!(!band.contains('\u{256d}'), "no pane card on empty center");
}

#[test]
fn render_tab_no_fullscreen_splash_on_split_with_a_live_pane() {
    use crate::center::{Branch, CenterTree, Dir};
    // A split (>= 2 leaves) where leaf 1 is live and leaf 2 is a fresh
    // placeholder whose materialize has seeded load_steps. The fullscreen splash
    // must NOT black out the existing pane — it renders normally and leaf 2 is an
    // empty card. (Regression: the loading splash flashed over the whole center.)
    let cols = 160usize;
    let rows = 40usize;
    let chrome = layout::compute(cols, rows, false, false); // full-width center

    let center = CenterTree::Split {
        dir: Dir::Row,
        children: vec![
            Branch {
                weight: 1.0,
                child: CenterTree::Leaf(1),
            },
            Branch {
                weight: 1.0,
                child: CenterTree::Leaf(2),
            },
        ],
    };
    let half = (chrome.center.cols / 2) as u16;
    let mut live = AlacrittyEmulator::new(chrome.center.rows as u16, half, 0);
    live.advance(b"LIVEPANE");

    let model = FrameModel {
        tabs: vec!["repo/home".into()],
        // The just-split leaf seeded a launch step — but with a sibling live pane
        // this must not raise the fullscreen splash.
        load_steps: vec![crate::chrome::LoadStep::active("shell")],
        ..Default::default()
    };
    let mut s = Surface::new(cols, rows);
    render_tab(
        &mut s,
        &chrome,
        &center,
        2,
        &model,
        &crate::panel::PanelUi::default(),
        |id| (id == 1).then_some(&live as &dyn PaneEmulator),
        &|id| format!("pane-{id}"),
        &|_| None,
    );
    let text = s.screen_chars_to_string();
    // The existing pane keeps rendering, and both cards have their ring/title.
    assert!(
        text.contains("LIVEPANE"),
        "live pane still painted under a split"
    );
    assert!(
        text.contains('\u{256d}'),
        "pane card rings drawn, not a splash"
    );
    assert!(
        text.contains(" pane-2 "),
        "the new (empty) leaf shows its card"
    );
    // No splash wordmark took over the center.
    assert!(
        !text.chars().any(|c| "▀▄█".contains(c)),
        "no fullscreen splash wordmark on a split: {text:?}"
    );
}

#[test]
fn full_frame_places_chrome_and_center_pane() {
    let cols = 160usize;
    let rows = 40usize;
    let chrome = layout::compute(cols, rows, true, true);

    let mut emu = AlacrittyEmulator::new(chrome.center.rows as u16, chrome.center.cols as u16, 0);
    emu.advance(b"CENTER-CONTENT");

    let model = FrameModel {
        tabs: vec!["repo/home".into()],
        active_tab: 0,
        sidebar_rows: vec![
            row(crate::sidebar::RowKind::Workspace, "repo"),
            row(crate::sidebar::RowKind::Worktree, "feat"),
        ],
        panel: crate::panel::PanelData {
            branch: "feat".into(),
            pr: Some(crate::panel::PrSummary {
                number: 42,
                title: "a pr".into(),
                state: "OPEN".into(),
                url: "https://example/42".into(),
                is_draft: false,
                review_decision: None,
            }),
            ..Default::default()
        },
        status: "Cmd-K  Alt-w new  Alt-o switch".into(),
        bars: thegn_core::config::BarsConfig {
            bottom_left: vec!["status".into()],
            ..Default::default()
        },
        ..Default::default()
    };

    let mut s = Surface::new(cols, rows);
    let center = crate::center::CenterTree::Leaf(1);
    // Pr section open (Work tab) so the #42 PR summary is on screen.
    let panel_ui = crate::panel::PanelUi {
        tab: crate::panel::PanelTab::Work,
        open: crate::panel::Section::Pr,
        ..Default::default()
    };
    render_tab(
        &mut s,
        &chrome,
        &center,
        1,
        &model,
        &panel_ui,
        |id| (id == 1).then_some(&emu as &dyn PaneEmulator),
        &|_| String::new(),
        &|_| None,
    );
    let l = lines(&s);

    // Masthead: the text brand on row 0; the tab chip rides the center
    // tab bar; the accordion sections fill the panel column; the
    // statusbar (last row) carries the status widget.
    assert!(l[0].contains("thegn"), "brand: {:?}", l[0]);
    let tabs_row = &l[chrome.center_tabs.y];
    assert!(
        tabs_row.contains("repo/home") || tabs_row.contains(" repo/home "),
        "tab chip on the center tab bar: {tabs_row:?}"
    );
    let panel_rect = chrome.panel.unwrap();
    let panel_col: String = l
        .iter()
        .map(|row| {
            row.chars()
                .skip(panel_rect.x)
                .take(panel_rect.cols)
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    // Default tab = Work (Pr section open with #42 PR data); tab bar is visible.
    assert!(
        panel_col.contains("git") && panel_col.contains("work") && panel_col.contains("system"),
        "tab bar in panel column: {panel_col:?}"
    );
    // Work tab sections are visible.
    assert!(
        panel_col.contains("pr") && panel_col.contains("issues"),
        "accordion sections fill the panel column: {panel_col:?}"
    );
    assert!(l[rows - 1].contains("Cmd-K"), "status: {:?}", l[rows - 1]);
    // Sidebar title and center content all present.
    let all = l.join("\n");
    assert!(all.contains("WORKSPACES"));
    assert!(all.contains("CENTER-CONTENT"));
    assert!(all.contains("#42"));
}

#[test]
fn statusbar_keyhints_stop_at_last_whole_binding() {
    // Three bindings; "a alpha" (7) + "   b bravo" (10) overflow a tight bar.
    let model = FrameModel {
        keyhints: vec![
            ("a".into(), "alpha".into()),
            ("b".into(), "bravo".into()),
            ("c".into(), "charlie".into()),
        ],
        bars: thegn_core::config::BarsConfig {
            bottom_left: vec!["keyhints".into()],
            bottom_right: vec![],
            ..Default::default()
        },
        ..Default::default()
    };
    // Budget = 16 - 2 = 14: " " (1) + "a alpha" (7) fits at 8; the next
    // binding would land at 18, so it is dropped whole.
    let mut s = Surface::new(16, 1);
    draw_statusbar(
        &mut s,
        Rect {
            x: 0,
            y: 0,
            cols: 16,
            rows: 1,
        },
        &model,
    );
    let text = s.screen_chars_to_string();
    assert!(text.contains("alpha"), "first binding shown: {text:?}");
    // No mid-binding cut: the dropped binding is fully absent, not "b…".
    assert!(
        !text.contains('\u{2026}'),
        "no ellipsis truncation: {text:?}"
    );
    assert!(
        !text.contains("bravo"),
        "overflowing binding dropped: {text:?}"
    );
    assert!(
        !text.contains("charlie"),
        "overflowing binding dropped: {text:?}"
    );

    // With ample width every binding is present, untouched.
    let mut wide = Surface::new(60, 1);
    draw_statusbar(
        &mut wide,
        Rect {
            x: 0,
            y: 0,
            cols: 60,
            rows: 1,
        },
        &model,
    );
    let wtext = wide.screen_chars_to_string();
    assert!(
        wtext.contains("alpha") && wtext.contains("bravo") && wtext.contains("charlie"),
        "all bindings fit when wide: {wtext:?}"
    );
}

/// The bottom-left `?` chip: painted by the real `draw_statusbar` (not just
/// the layout helper), present with the shipped default `[bars] bottom_left`,
/// and clickable at the cells it occupies.
#[test]
fn statusbar_help_chip_is_painted_and_clickable_by_default() {
    let model = FrameModel {
        keyhints: vec![("a".into(), "alpha".into())],
        bars: thegn_core::config::BarsConfig {
            bottom_right: vec![],
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(
        model.bars.bottom_left.contains(&"help".to_string()),
        "shipped default includes the chip: {:?}",
        model.bars.bottom_left
    );
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 40,
        rows: 1,
    };
    let mut s = Surface::new(40, 1);
    draw_statusbar(&mut s, rect, &model);
    let text = s.screen_chars_to_string();
    assert!(text.contains('?'), "chip painted: {text:?}");
    assert!(text.contains("alpha"), "keyhints still fit: {text:?}");

    // The hit-test span lands on a cell the chip actually painted.
    let (_, r) = crate::statusbar_left::left_item_spans(&model, rect)
        .into_iter()
        .find(|(id, _)| *id == crate::chrome::BarItemId::Help)
        .expect("help span");
    let row: Vec<char> = text.lines().next().unwrap_or_default().chars().collect();
    assert!(
        (r.x..r.x + r.cols).any(|c| row.get(c) == Some(&'?')),
        "span {r:?} covers the painted `?` in {text:?}"
    );
}

#[test]
fn statusbar_tests_widget_renders_pass_fail_rollup() {
    use crate::panel::{PanelData, TestsLite};
    let bars = || thegn_core::config::BarsConfig {
        bottom_left: vec![],
        bottom_right: vec!["tests".into()],
        ..Default::default()
    };
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 40,
        rows: 1,
    };

    // All-pass run: only the ✓ count, no ✗.
    let pass = FrameModel {
        panel: PanelData {
            tests: Some(TestsLite {
                passed: 12,
                ..Default::default()
            }),
            ..Default::default()
        },
        bars: bars(),
        ..Default::default()
    };
    let mut s = Surface::new(40, 1);
    draw_statusbar(&mut s, rect, &pass);
    let text = s.screen_chars_to_string();
    assert!(text.contains("\u{2713}12"), "pass count shown: {text:?}");
    assert!(
        !text.contains('\u{2717}'),
        "no fail glyph all-pass: {text:?}"
    );

    // Mixed run: ✓ and ✗ both shown.
    let mixed = FrameModel {
        panel: PanelData {
            tests: Some(TestsLite {
                passed: 8,
                failed: 3,
                ..Default::default()
            }),
            ..Default::default()
        },
        bars: bars(),
        ..Default::default()
    };
    let mut s2 = Surface::new(40, 1);
    draw_statusbar(&mut s2, rect, &mixed);
    let t2 = s2.screen_chars_to_string();
    assert!(
        t2.contains("\u{2713}8") && t2.contains("\u{2717}3"),
        "pass+fail counts shown: {t2:?}"
    );

    // No run yet (default counts) → widget hidden.
    let empty = FrameModel {
        panel: PanelData {
            tests: Some(TestsLite::default()),
            ..Default::default()
        },
        bars: bars(),
        ..Default::default()
    };
    let mut s3 = Surface::new(40, 1);
    draw_statusbar(&mut s3, rect, &empty);
    let t3 = s3.screen_chars_to_string();
    assert!(
        !t3.contains('\u{2713}') && !t3.contains('\u{2717}'),
        "widget hidden with no counts: {t3:?}"
    );
}

/// A minimal panel model with one unstaged change.
fn panel_model() -> FrameModel {
    use crate::panel::{ChangeRow, PanelData};
    FrameModel {
        panel: PanelData {
            branch: "feat".into(),
            changes: vec![ChangeRow {
                status: "M".into(),
                dir: "src/".into(),
                name: "main.rs".into(),
                path: "src/main.rs".into(),
                added: 3,
                deleted: 1,
                ..Default::default() // stage: Unstaged, incoming: false
            }],
            ..Default::default()
        },
        panel_focused: true,
        ..Default::default()
    }
}

#[test]
fn panel_renders_accordion_sections_and_open_content() {
    use crate::panel::PanelUi;
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 44,
        rows: 30,
    };
    let model = panel_model();
    let ui = PanelUi::default(); // tab = Git
    let mut s = Surface::new(44, 30);
    draw_panel(&mut s, rect, &model, &ui);
    let text = s.screen_chars_to_string();
    // Active-tab sections (Git: changes, commits, branches, stash, files)
    // are on screen; other-tab sections are hidden.
    for sec in ui.tab_sections() {
        assert!(
            text.contains(sec.label()),
            "{} missing: {text:?}",
            sec.label()
        );
    }
    // Tab bar labels are always visible.
    assert!(text.contains("git"), "tab bar: {text:?}");
    assert!(text.contains("work"), "tab bar: {text:?}");
    assert!(text.contains("system"), "tab bar: {text:?}");
    assert!(text.contains("feat"), "branch header: {text:?}");
    assert!(text.contains("main.rs"), "open section content: {text:?}");
    // Help hints moved to the bottom bar: section mode offers the open
    // affordance (Enter to drill into rows), row mode the section's actions.
    assert!(
        panel_help_pairs(&crate::panel::PanelUi::default())
            .iter()
            .any(|(_, l)| l == "open")
    );
    // Row mode at the resting (Normal) width: `git_key` drops every
    // non-navigation message there, so the bar offers the widen key instead
    // of advertising `stage` (which would not dispatch).
    let row_mode = PanelUi {
        row_mode: true,
        ..Default::default()
    };
    assert!(
        panel_help_pairs(&row_mode)
            .iter()
            .any(|(_, l)| l == "widen")
    );
    let row_mode_wide = PanelUi {
        row_mode: true,
        width: crate::layout::PanelWidth::Full,
        ..Default::default()
    };
    assert!(
        panel_help_pairs(&row_mode_wide)
            .iter()
            .any(|(_, l)| l == "stage")
    );
    // During an active merge conflict the flow hint leads and replaces the
    // generic "m flow menu" entry in the table.
    let merge_flow = PanelUi {
        row_mode: true,
        width: crate::layout::PanelWidth::Full,
        git: crate::panel::gitui::GitUi {
            flow: crate::panel::gitui::GitFlow::Merge(crate::panel::gitui::SequencerUi {
                onto: "main".to_string(),
                conflict: true,
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    let mf_pairs = panel_help_pairs(&merge_flow);
    assert_eq!(
        mf_pairs[0],
        ("m".to_string(), "merge continue/abort".to_string())
    );
    // The generic "m flow menu" entry is suppressed (deduplicated by chord).
    assert!(!mf_pairs.iter().any(|(_, l)| l == "flow menu"));
    // Degenerate rects never panic or paint.
    let mut tiny = Surface::new(44, 30);
    draw_panel(
        &mut tiny,
        Rect {
            x: 0,
            y: 0,
            cols: 0,
            rows: 0,
        },
        &model,
        &crate::panel::PanelUi::default(),
    );
}

#[test]
fn focused_panel_reveals_navigation_footer_from_live_keyhints() {
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 44,
        rows: 30,
    };
    // A short panel (one change) over a tall rect leaves blank tail rows for
    // the footer. The pairs come from `model.keyhints` — the dynamic source.
    let mut model = panel_model(); // panel_focused: true
    model.keyhints = vec![
        ("↵".to_string(), "open".to_string()),
        ("j/k".to_string(), "row".to_string()),
    ];
    let mut s = Surface::new(44, 30);
    draw_panel(&mut s, rect, &model, &crate::panel::PanelUi::default());
    let text = s.screen_chars_to_string();
    assert!(text.contains("NAVIGATE"), "footer title missing: {text:?}");
    assert!(
        text.contains("open"),
        "live keyhint label missing: {text:?}"
    );
    assert!(text.contains("j/k"), "live keyhint chord missing: {text:?}");
}

#[test]
fn unfocused_panel_hides_navigation_footer() {
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 44,
        rows: 30,
    };
    let mut model = panel_model();
    model.panel_focused = false;
    model.keyhints = vec![("↵".to_string(), "open".to_string())];
    let mut s = Surface::new(44, 30);
    draw_panel(&mut s, rect, &model, &crate::panel::PanelUi::default());
    let text = s.screen_chars_to_string();
    assert!(
        !text.contains("NAVIGATE"),
        "footer must hide when panel not focused: {text:?}"
    );
}

#[test]
fn dense_panel_shows_no_navigation_footer() {
    // A short rect the accordion fills leaves no blank tail space, so the
    // footer stays hidden (mirrors the sidebar's "full list shows no hints").
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 44,
        rows: 8,
    };
    let mut model = panel_model();
    model.keyhints = vec![("↵".to_string(), "open".to_string())];
    let mut s = Surface::new(44, 8);
    draw_panel(&mut s, rect, &model, &crate::panel::PanelUi::default());
    let text = s.screen_chars_to_string();
    assert!(
        !text.contains("NAVIGATE"),
        "footer must hide when the panel body fills the rect: {text:?}"
    );
}

fn layout_hint_model() -> FrameModel {
    let mut model = panel_model();
    for (id, _) in crate::panel::layout_hints::ROWS {
        model
            .chord_hints
            .insert((*id).to_string(), format!("chord-{id}"));
    }
    model
}

#[test]
fn panel_shows_layout_keys_block_and_follows_a_rebind() {
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 44,
        rows: 30,
    };
    let mut model = layout_hint_model();
    model.chord_hints.insert("zoom".into(), "Ctrl-q".into());
    let ui = crate::panel::PanelUi {
        tab: crate::panel::PanelTab::Help,
        ..Default::default()
    };
    let mut s = Surface::new(44, 30);
    draw_panel(&mut s, rect, &model, &ui);
    let text = s.screen_chars_to_string();
    assert!(text.contains("LAYOUT KEYS"), "title missing: {text:?}");
    assert!(
        text.contains("Ctrl-q"),
        "rebound zoom chord missing: {text:?}"
    );
    assert!(
        text.contains("pane to own tab"),
        "break row missing: {text:?}"
    );
}

#[test]
fn panel_shows_the_focused_panes_keys_below_content_and_skips_layout_dupes() {
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 44,
        rows: 40,
    };
    let mut model = layout_hint_model();
    model.panel_focused = false;
    model.center_focused = true;
    model.keyhints = vec![
        ("chord-zoom".to_string(), "zoom twice".to_string()),
        ("Alt-n".to_string(), "new pane here".to_string()),
    ];
    let ui = crate::panel::PanelUi {
        tab: crate::panel::PanelTab::Help,
        ..Default::default()
    };
    let mut s = Surface::new(44, 40);
    draw_panel(&mut s, rect, &model, &ui);
    let text = s.screen_chars_to_string();
    assert!(text.contains("PANE KEYS"), "title missing: {text:?}");
    assert!(text.contains("new pane here"), "pane key missing: {text:?}");
    assert!(
        !text.contains("zoom twice"),
        "a chord the Layout block shows must not repeat: {text:?}"
    );
    assert!(text.contains("LAYOUT KEYS"), "layout block kept: {text:?}");

    model.context_hints_off = true;
    let mut s = Surface::new(44, 40);
    draw_panel(&mut s, rect, &model, &ui);
    assert!(!s.screen_chars_to_string().contains("PANE KEYS"));
}

#[test]
fn pane_key_hints_render_theme_keycaps_and_keep_keys_at_narrow_widths() {
    let original = palette_snapshot();
    for name in ["prism", "light"] {
        let mut palette = theme::preset(name).expect("shipped theme preset");
        theme::extend_palette(&mut palette);
        set_palette(palette.clone());

        for cols in [24, 44] {
            let model = FrameModel {
                center_focused: true,
                keyhints: vec![("Alt-n".into(), "very long pane action".into())],
                ..Default::default()
            };
            // Keep a long action so the narrow render proves the keycap wins
            // its width and the action gets the ellipsis.
            let pairs = crate::panel::context_hints::rows(&model, cols, 3, &[]);
            assert_eq!(pairs.len(), 1);
            let mut surface = Surface::new(cols, 2);
            draw_panel_hints(
                &mut surface,
                Rect {
                    x: 0,
                    y: 0,
                    cols,
                    rows: 2,
                },
                " PANE KEYS ",
                &pairs,
            );
            let rendered = lines(&surface);
            assert!(
                rendered[1].contains("Alt-n"),
                "{name} / {cols}: {rendered:?}"
            );
            if cols == 24 {
                assert!(
                    rendered[1].contains("…"),
                    "action should truncate: {rendered:?}"
                );
            } else {
                assert!(
                    rendered[1].contains("very long pane action"),
                    "{rendered:?}"
                );
            }

            let cells = surface.screen_cells();
            let title = &cells[0][1];
            assert_eq!(title.attrs().foreground(), theme_color(&palette.accent));
            let action = &cells[1][1];
            assert_eq!(action.attrs().foreground(), theme_color(&palette.dim));
            assert_eq!(action.attrs().background(), theme_color(&palette.panel));
            assert_eq!(
                action.attrs().intensity(),
                termwiz::cell::Intensity::Bold,
                "{name} / {cols}: action should be bold"
            );
            let cap_x = cols - (" Alt-n ".len());
            let key = &cells[1][cap_x + 1];
            assert_eq!(key.attrs().foreground(), theme_color(&palette.text));
            assert_eq!(key.attrs().background(), theme_color(&palette.raise));
            assert_eq!(
                key.attrs().intensity(),
                termwiz::cell::Intensity::Bold,
                "{name} / {cols}: keycap should match the Keys view"
            );
        }
    }
    set_palette(original);
}

#[test]
fn panel_layout_keys_block_hides_when_disabled_or_cramped() {
    let mut model = layout_hint_model();
    model.layout_hints_off = true;
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 44,
        rows: 30,
    };
    let mut s = Surface::new(44, 30);
    draw_panel(&mut s, rect, &model, &crate::panel::PanelUi::default());
    assert!(!s.screen_chars_to_string().contains("LAYOUT KEYS"));
    // Enabled, but a rect the panel body fills leaves no room for it.
    let model = layout_hint_model();
    let tiny = Rect {
        x: 0,
        y: 0,
        cols: 44,
        rows: 8,
    };
    let mut s = Surface::new(44, 8);
    draw_panel(&mut s, tiny, &model, &crate::panel::PanelUi::default());
    assert!(!s.screen_chars_to_string().contains("LAYOUT KEYS"));
}

#[test]
fn panel_hits_expose_all_sections_at_distinct_rows() {
    use crate::panel::{PanelHit, PanelUi};
    let rect = Rect {
        x: 0,
        y: 3,
        cols: 44,
        rows: 30,
    };
    let model = panel_model();
    let hits = panel_hits(&model, &crate::panel::PanelUi::default(), rect);
    let section_rows: Vec<usize> = hits
        .iter()
        .filter(|(_, h)| matches!(h, PanelHit::OpenSection(_)))
        .map(|(y, _)| *y)
        .collect();
    // Default tab = Git → 5 sections shown (Changes, Commits, Branches, Stash, Files).
    let default_ui = PanelUi::default();
    assert_eq!(
        section_rows.len(),
        default_ui.tab_sections().len(),
        "hits: {hits:?}"
    );
    let mut dedup = section_rows.clone();
    dedup.dedup();
    assert_eq!(dedup, section_rows, "section rows are distinct + ordered");
    for y in &section_rows {
        assert!(*y >= rect.y && *y < rect.y + rect.rows, "y in rect: {y}");
    }
}

#[test]
fn checks_render_inside_the_open_git_section() {
    use crate::panel::{CheckLine, CheckState, PanelUi, PrSummary, Section};
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 44,
        rows: 30,
    };
    let mut model = panel_model();
    model.panel.pr = Some(PrSummary {
        number: 42,
        title: "a pr".into(),
        state: "OPEN".into(),
        url: "https://example/42".into(),
        is_draft: false,
        review_decision: None,
    });
    model.panel.checks = vec![
        CheckLine {
            name: "build".into(),
            state: CheckState::Pass,
            duration_secs: None,
            details_url: None,
        },
        CheckLine {
            name: "lint".into(),
            state: CheckState::Fail,
            duration_secs: None,
            details_url: None,
        },
    ];
    let ui = PanelUi {
        tab: crate::panel::PanelTab::Work,
        open: Section::Pr,
        ..Default::default()
    };
    let mut s = Surface::new(44, 30);
    draw_panel(&mut s, rect, &model, &ui);
    let text = s.screen_chars_to_string();
    assert!(text.contains("CHECKS"), "{text:?}");
    assert!(text.contains("build"), "{text:?}");
    assert!(text.contains("lint"), "{text:?}");
    assert!(text.contains("#42"), "{text:?}");
}

#[test]
fn center_shows_splash_agrees_across_render_paths() {
    use crate::center::{CenterTree, Dir};
    let area = Rect {
        x: 0,
        y: 0,
        cols: 40,
        rows: 20,
    };

    // No live pane ⇒ splash (fresh launch before the PTY forks, or all dead).
    let frames = CenterTree::single(1).layout_framed(area);
    let empty = FrameModel::default();
    assert!(center_shows_splash(&frames, &empty, |_| false));

    // Single live leaf, launch steps in progress ⇒ splash (the local-devenv
    // build case that used to flash through the incremental path).
    let loading = FrameModel {
        load_steps: vec![
            LoadStep::done("sandbox"),
            LoadStep::done("container (host)"),
            LoadStep::active("shell"),
        ],
        ..FrameModel::default()
    };
    assert!(center_shows_splash(&frames, &loading, |_| true));

    // Single live leaf, no steps ⇒ pane content, never the splash.
    assert!(!center_shows_splash(&frames, &empty, |_| true));

    // A ≥2-leaf split never takes the fullscreen splash even mid-launch — the
    // existing pane keeps rendering while the new leaf fills in.
    let mut tree = CenterTree::single(1);
    assert!(tree.split(1, Dir::Row, 2));
    let split_frames = tree.layout_framed(area);
    assert_eq!(split_frames.len(), 2);
    assert!(!center_shows_splash(&split_frames, &loading, |_| true));
}

#[test]
fn splash_retires_when_a_pane_goes_live_with_no_load_steps() {
    // The "loading screen never went away" edge: `load_steps` is ALREADY empty
    // (bring-up finished, no chrome `dirty` will flip) and then the pane goes
    // live. `center_shows_splash` must go true→false purely on the `any_live`
    // flip — the signal the render loop watches to force a full frame so the
    // splash's blank rows are cleared instead of sticking under incremental
    // pane output. Guards the state the fix keys on.
    use crate::center::CenterTree;
    let area = Rect {
        x: 0,
        y: 0,
        cols: 40,
        rows: 20,
    };
    let frames = CenterTree::single(1).layout_framed(area);
    let no_steps = FrameModel::default();
    // Before the pane forks: no live leaf, no steps ⇒ splash.
    assert!(center_shows_splash(&frames, &no_steps, |_| false));
    // The instant the pane is live (still no steps) ⇒ splash retires.
    assert!(!center_shows_splash(&frames, &no_steps, |_| true));
}

/// Regression (bars audit): the statusbar's right cluster had no priority
/// shedding, so a long transient status (or a narrow terminal) truncated the
/// *tail* — daemon chip, LOCKED, MQ, CI, `✋`, `⚑` — while `12.3k LOC` kept
/// its cells, and the hit table was built from the untruncated list. Now the
/// fitted list is the one painted, the one hit-tested, and the one ←/→ walks;
/// the alarms survive and every span covers cells its item actually painted.
#[test]
fn statusbar_overflow_sheds_widgets_first_and_spans_match_paint() {
    let model = FrameModel {
        bars: thegn_core::config::BarsConfig {
            bottom_left: vec!["help".into(), "keyhints".into()],
            bottom_right: vec!["loc".into(), "disk".into(), "status".into()],
            ..Default::default()
        },
        loc: Some(thegn_core::loc::LocReport::total_only(12_345)),
        status: "Persistent session expired; press Enter to relaunch (Esc for a shell)".into(),
        key_locked: true,
        sidebar_status: {
            let mut st = crate::sidebar::SidebarStatus::default();
            st.attention.insert(
                "/wt/b".into(),
                thegn_core::attention::AttentionScore {
                    tier: thegn_core::attention::AttentionTier::Blocked,
                    sub: 0,
                    reason: thegn_core::attention::AttentionReason::AgentNeedsInput,
                    since: None,
                    episode: 0,
                },
            );
            st
        },
        ..Default::default()
    };
    for cols in [60usize, 80, 100] {
        let rect = Rect {
            x: 0,
            y: 0,
            cols,
            rows: 1,
        };
        let items = crate::chrome::statusbar_items_fitted(&model, cols);
        let ids: Vec<BarItemId> = items.iter().map(|(id, _)| id.clone()).collect();
        assert!(
            ids.contains(&BarItemId::Badge(BarBadge::Persist)),
            "daemon chip dropped at cols={cols}: {ids:?}"
        );
        assert!(
            ids.contains(&BarItemId::Badge(BarBadge::Lock)),
            "LOCKED dropped at cols={cols}: {ids:?}"
        );
        assert!(
            ids.contains(&BarItemId::Badge(BarBadge::Attention)),
            "✋ dropped at cols={cols}: {ids:?}"
        );
        let mut s = Surface::new(cols, 1);
        draw_statusbar(&mut s, rect, &model);
        let text = s.screen_chars_to_string();
        let row: Vec<char> = text.lines().next().unwrap_or_default().chars().collect();
        assert!(
            row.contains(&'?'),
            "help chip must be painted at cols={cols}: {text:?}"
        );
        // Every right-cluster span covers the cells its own text was painted on.
        for ((id, segs), (sid, r)) in items
            .iter()
            .zip(crate::chrome::statusbar_item_spans(&model, rect))
        {
            assert_eq!(*id, sid);
            let painted: String = row[r.x..r.x + r.cols].iter().collect();
            let expect: String = segs.iter().map(|s| s.text.as_str()).collect();
            assert_eq!(
                painted.trim(),
                expect.trim(),
                "span for {id:?} at cols={cols} covers {painted:?}, painted {expect:?}"
            );
        }
        // The help span covers the painted `?`.
        let (_, hr) = crate::statusbar_left::left_item_spans(&model, rect)
            .into_iter()
            .find(|(id, _)| *id == BarItemId::Help)
            .expect("help span present");
        assert!((hr.x..hr.x + hr.cols).any(|c| row.get(c) == Some(&'?')));
    }
}

#[test]
fn statusbar_never_overlaps() {
    let model = FrameModel {
        bars: thegn_core::config::BarsConfig {
            bottom_left: vec!["help".into(), "keyhints".into()],
            bottom_right: vec!["loc".into(), "status".into()],
            ..Default::default()
        },
        loc: Some(thegn_core::loc::LocReport::total_only(12_345)),
        status: "status: 你好 — a long message that must be clipped at a cell boundary".into(),
        key_locked: true,
        keyhints: vec![("Alt-n".into(), "next pane".into())],
        ..Default::default()
    };

    for cols in 10..=200 {
        let rect = Rect {
            x: 0,
            y: 0,
            cols,
            rows: 1,
        };
        let items = crate::chrome::statusbar_items_fitted(&model, cols);
        let (right, _) = crate::chrome::statusbar_right_layout(&items, None);
        let right_width = crate::seg::seg_width(&right);
        let left_budget = crate::chrome::statusbar_left_budget(&model, rect);
        assert!(
            right_width <= cols && left_budget + right_width <= cols,
            "clusters overlap at width {cols}: left budget={left_budget}, right={right_width}"
        );

        let left_spans = crate::statusbar_left::left_item_spans(&model, rect);
        let right_spans = crate::chrome::statusbar_item_spans(&model, rect);
        for (id, span) in left_spans.iter().chain(right_spans.iter()) {
            assert!(
                span.x + span.cols <= cols,
                "{id:?} span {span:?} escapes width {cols}"
            );
        }
        for (_, left) in &left_spans {
            for (_, right) in &right_spans {
                assert!(
                    left.x + left.cols <= right.x || right.x + right.cols <= left.x,
                    "spans overlap at width {cols}: {left:?} and {right:?}"
                );
            }
        }

        let mut surface = Surface::new(cols, 1);
        draw_statusbar(&mut surface, rect, &model);
        let row = surface.screen_chars_to_string();
        assert!(
            thegn_core::ui_text::text_cells(row.lines().next().unwrap_or_default()) <= cols,
            "rendered row exceeds width {cols}: {row:?}"
        );
    }
}

#[test]
fn statusbar_keeps_locked_and_daemon_chips_visible_with_aligned_spans() {
    let model = FrameModel {
        bars: thegn_core::config::BarsConfig {
            bottom_left: vec!["help".into(), "keyhints".into()],
            ..Default::default()
        },
        daemon_state: crate::chrome::DaemonChipState::Persist,
        key_locked: true,
        keyhints: vec![("Alt-n".into(), "next pane".into())],
        ..Default::default()
    };
    let rect = Rect {
        x: 0,
        y: 0,
        cols: 10,
        rows: 1,
    };
    let items = crate::chrome::statusbar_items_fitted(&model, rect.cols);
    assert_eq!(
        items.iter().map(|(id, _)| id.clone()).collect::<Vec<_>>(),
        [
            BarItemId::Badge(BarBadge::Lock),
            BarItemId::Badge(BarBadge::Persist)
        ]
    );
    let mut surface = Surface::new(rect.cols, rect.rows);
    draw_statusbar(&mut surface, rect, &model);
    let row = lines(&surface)[0].clone();
    assert!(row.contains('⌁'), "compact lock marker missing: {row:?}");
    assert!(row.contains('◆'), "daemon marker missing: {row:?}");
    for (id, span) in crate::chrome::statusbar_item_spans(&model, rect) {
        let painted: String = row.chars().skip(span.x).take(span.cols).collect();
        let expected = items
            .iter()
            .find(|(candidate, _)| *candidate == id)
            .map(|(_, segs)| segs.iter().map(|seg| seg.text.as_str()).collect::<String>())
            .expect("every painted keeper has an item");
        assert_eq!(painted.trim(), expected.trim(), "{id:?}: {span:?}");
        assert!(span.x + span.cols <= rect.cols, "out of row: {span:?}");
    }
}

#[test]
fn statusbar_left_and_right_match_fixed_golden_frames() {
    crate::caps::test_override::with_unicode(thegn_core::termcaps::UnicodeLevel::Full, || {
        let mut sidebar_status = crate::sidebar::SidebarStatus::default();
        sidebar_status.attention.insert(
            "/wt/b".into(),
            thegn_core::attention::AttentionScore {
                tier: thegn_core::attention::AttentionTier::Blocked,
                sub: 0,
                reason: thegn_core::attention::AttentionReason::AgentNeedsInput,
                since: None,
                episode: 0,
            },
        );
        let model = FrameModel {
            bars: thegn_core::config::BarsConfig {
                bottom_left: vec!["help".into(), "keyhints".into()],
                bottom_right: vec!["loc".into()],
                ..Default::default()
            },
            loc: Some(thegn_core::loc::LocReport::total_only(12_345)),
            daemon_state: crate::chrome::DaemonChipState::Persist,
            key_locked: true,
            sync_panes: true,
            keyhints: vec![("Alt-n".into(), "next pane".into())],
            sidebar_status,
            ..Default::default()
        };
        let golden_left = "  ?  Alt-n next pane";
        let golden_right = "12.3k LOC  ✋ 1   ⌁ LOCKED   ⧉ SYNC   ◆  ";
        for cols in [30usize, 50, 80, 120, 200] {
            let rect = Rect {
                x: 0,
                y: 0,
                cols,
                rows: 1,
            };
            let (left, _) = crate::statusbar_left::left_layout(
                &model,
                crate::chrome::statusbar_left_budget(&model, rect),
            );
            let left_text: String = left.iter().map(|seg| seg.text.as_str()).collect();
            let expected_left = if cols >= 80 { golden_left } else { "  ?  " };
            assert_eq!(left_text, expected_left, "left cluster at {cols}");
            assert_eq!(
                crate::seg::seg_width(&left),
                thegn_core::ui_text::text_cells(expected_left),
                "left cluster width at {cols}"
            );

            let expected_right = if cols == 30 {
                "  ✋ 1   ⌁ LOCKED   ◆  "
            } else {
                golden_right
            };
            let left_width = thegn_core::ui_text::text_cells(expected_left);
            let right_width = thegn_core::ui_text::text_cells(expected_right);
            let expected = format!(
                "{expected_left}{}{expected_right}",
                " ".repeat(cols - left_width - right_width)
            );
            let mut surface = Surface::new(cols, 1);
            draw_statusbar(&mut surface, rect, &model);
            assert_eq!(lines(&surface)[0], expected, "golden at {cols}");
        }
    });
}

/// Regression: with the *shipped* `top_right` (nine stats, five of which the
/// old fit could never shed) the masthead at laptop widths ate the brand and
/// the active app chip — ` þ theg…` with no `work`/`observe` pill at all.
#[test]
fn masthead_keeps_active_chip_with_the_default_stats_set_at_narrow_widths() {
    let model = FrameModel {
        bars: thegn_core::config::BarsConfig::default(),
        app_tabs: vec!["work".into(), "chat".into(), "observe".into()],
        active_app: 2,
        stats: thegn_metrics::StatsSnapshot {
            cpu_pct: Some(50),
            mem_gib: Some((4.0, 16.0)),
            disk_free_pct: Some(40),
            ..Default::default()
        },
        ..Default::default()
    };
    for cols in [40usize, 50, 60, 75, 96] {
        let lay = crate::masthead::masthead_layout(&model, cols, None);
        let left_text: String = lay.left.iter().map(|s| s.text.as_str()).collect();
        assert!(
            left_text.contains("observe"),
            "active chip missing at cols={cols}: {left_text:?}"
        );
        let lw = crate::seg::seg_width(&lay.left);
        let rw = crate::seg::seg_width(&lay.right);
        assert!(
            lw + rw + usize::from(rw > 0) <= cols,
            "overlap at cols={cols}: left={lw} right={rw}"
        );
    }
}

/// Regression: the linked-issue badge after the worktree leaf was painted, then
/// the first tab chip was placed two cells after the leaf — over the number.
#[test]
fn issue_badge_is_not_overpainted_by_the_first_tab_chip() {
    let model = FrameModel {
        worktree: "app/feat".into(),
        tabs: vec!["1".into(), "2".into()],
        panel: crate::panel::PanelData {
            tracker_links: vec!["linear:ABC-412".into()],
            tracker_issues: vec![thegn_core::issue::Issue {
                id: "linear:ABC-412".into(),
                number: "412".into(),
                ..Default::default()
            }],
            ..Default::default()
        },
        ..Default::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 80,
        rows: 1,
    };
    let mut s = Surface::new(80, 1);
    draw_center_tabs(&mut s, strip, &model);
    let text = s.screen_chars_to_string();
    assert!(
        text.contains("412"),
        "issue number must be visible: {text:?}"
    );
    let row: Vec<char> = text.lines().next().unwrap_or_default().chars().collect();
    let badge_at = row.iter().position(|c| *c == '\u{25c8}').unwrap();
    let first_chip = (0..80)
        .find(|x| center_tab_hit(&model, strip, *x).is_some())
        .expect("a tab chip is painted");
    // ` ◈412` is four cells; the chip must start after them.
    assert!(
        first_chip >= badge_at + 4,
        "chip at {first_chip} overlaps badge at {badge_at}: {text:?}"
    );
}

#[test]
fn resolved_slot_cache_matches_direct_palette_resolution() {
    // `col()` now reads a pre-resolved array rebuilt by `set_palette`; it must
    // stay bit-identical to resolving the slot's "r;g;b" through
    // `theme_color(slot_rgb(..))` for every slot, including after a swap.
    // (Process-global palette: run both palettes inside one test so parallel
    // test threads can't interleave a different install between assertions.)
    let swapped = theme::Palette {
        accent: "1;2;3".to_string(),
        text: "250;250;250".to_string(),
        ..theme::Palette::default()
    };
    for p in [theme::Palette::default(), swapped] {
        set_palette(p.clone());
        for s in S::ALL {
            assert_eq!(
                col(s),
                theme_color(slot_rgb(&p, s)),
                "slot {s:?} diverged from direct resolution"
            );
        }
    }
    set_palette(theme::Palette::default());
}

#[test]
fn statusbar_renders_plugin_segments_in_the_cluster_gap() {
    use thegn_core::plugin_api::{Span, StyleRole, View};
    let chrome = layout::compute(160, 10, false, false);
    let paint = |segments: Vec<(String, View)>| -> String {
        let model = FrameModel {
            plugin_segments: segments,
            ..Default::default()
        };
        let mut s = Surface::new(160, 10);
        draw_statusbar(&mut s, chrome.statusbar, &model);
        s.screen_chars_to_string()
    };
    // No segments is exactly the default-model frame.
    let base = paint(Vec::new());
    assert_eq!(base, paint(Vec::new()), "empty segments change nothing");
    // A segment's text lands in the bar.
    let with = paint(vec![(
        "mail".into(),
        View::line([Span::styled("3 mails", StyleRole::Default)]),
    )]);
    assert!(with.contains("3 mails"), "{with:?}");
    assert_ne!(base, with);
}

#[test]
fn statusbar_plugin_segments_degrade_by_skipping_not_clipping() {
    use thegn_core::plugin_api::{Span, StyleRole, View};
    let model = FrameModel {
        plugin_segments: vec![(
            "wide".into(),
            View::line([Span::styled(
                "this segment is far too wide for a tiny bar",
                StyleRole::Default,
            )]),
        )],
        ..Default::default()
    };
    // A bar too narrow for the segment paints without it (and a zero-width
    // rect never panics).
    let mut s = Surface::new(20, 2);
    draw_statusbar(
        &mut s,
        Rect {
            x: 0,
            y: 0,
            cols: 20,
            rows: 1,
        },
        &model,
    );
    assert!(!s.screen_chars_to_string().contains("too wide"));
    draw_statusbar(
        &mut s,
        Rect {
            x: 0,
            y: 1,
            cols: 0,
            rows: 1,
        },
        &model,
    );
}

#[test]
fn rule_level_treats_a_disabled_rule_as_normal() {
    use thegn_core::resource_alert::AlertRule;
    let r = |warn, critical| AlertRule { warn, critical };

    // The ordinary rising ladder.
    assert_eq!(rule_level(0.5, &r(1.5, 3.0)), Level::Normal);
    assert_eq!(rule_level(1.5, &r(1.5, 3.0)), Level::Warn);
    assert_eq!(rule_level(2.9, &r(1.5, 3.0)), Level::Warn);
    assert_eq!(rule_level(3.0, &r(1.5, 3.0)), Level::Crit);

    // 0 means DISABLED, not "every value exceeds it". Getting this wrong paints
    // the whole bar red on a machine that opted out of the alert.
    assert_eq!(rule_level(9.9, &r(0.0, 0.0)), Level::Normal);
    // One level off, the other live.
    assert_eq!(rule_level(9.9, &r(0.0, 3.0)), Level::Crit);
    assert_eq!(rule_level(2.0, &r(0.0, 3.0)), Level::Normal);

    // An unobserved metric must not colour anything.
    assert_eq!(rule_level(f32::NAN, &r(1.5, 3.0)), Level::Normal);
}

/// A fresh, fully-populated reading. `fetched_at` is relative to `now` so the
/// freshness tests can place it either side of a threshold.
fn wx(
    now: i64,
    age_secs: i64,
    sky: thegn_core::weather::Sky,
) -> thegn_core::weather::WeatherSnapshot {
    thegn_core::weather::WeatherSnapshot {
        provider: "wttr_in".into(),
        place: "Berlin".into(),
        sky,
        description: "Partly cloudy".into(),
        temp: 18.0,
        feels_like: 17.0,
        hi: 22.0,
        lo: 11.0,
        humidity_pct: 41,
        wind: 12.0,
        units: thegn_core::weather::Units::Metric,
        fetched_at: now - age_secs,
        forecast: Vec::new(),
    }
}

/// A model whose weather is `snap`, with the shipped `[weather]` thresholds.
fn weather_model(snap: thegn_core::weather::WeatherSnapshot) -> FrameModel {
    FrameModel {
        weather: Some(snap),
        weather_cfg: thegn_core::config_weather::WeatherConfig::default(),
        ..Default::default()
    }
}

#[test]
fn the_weather_widget_hides_without_a_reading() {
    // Nothing delivered yet — and, since `[weather]` off means nothing is ever
    // delivered, this is also the disabled case. Absent, never a placeholder.
    let model = FrameModel::default();
    assert!(
        model.weather.is_none(),
        "sanity: default model has no reading"
    );
    assert!(masthead_widget("weather", &model).is_none());
}

#[test]
fn the_weather_widget_shows_glyph_and_temperature() {
    use thegn_core::weather::Sky;
    let now = wall_clock().timestamp();
    let glyphs = crate::caps::active_glyphs();

    let w = masthead_widget("weather", &weather_model(wx(now, 0, Sky::Clear)))
        .expect("a fresh reading renders");
    assert_eq!(w.text, format!("{} 18\u{00b0}C", glyphs.wx_clear));

    // `Sky::Unknown` has no glyph, so the temperature stands alone — no leading
    // space, which would read as a missing character.
    let w = masthead_widget("weather", &weather_model(wx(now, 0, Sky::Unknown)))
        .expect("an unknown sky still renders its temperature");
    assert_eq!(w.text, "18\u{00b0}C");
}

#[test]
fn a_stale_reading_dims_and_an_expired_one_disappears() {
    use thegn_core::weather::Sky;
    let now = wall_clock().timestamp();
    let cfg = thegn_core::config_weather::WeatherConfig::default();

    // Fresh: the ordinary dim of every quiet bar widget.
    let fresh = masthead_widget("weather", &weather_model(wx(now, 60, Sky::Clear)))
        .expect("fresh reading shows");
    assert_eq!(fresh.fg, col(S::Dim));

    // Stale: dimmer still. A quiet caveat, deliberately not a colour — nobody
    // needs an alert because the forecast is three hours old.
    let stale = masthead_widget(
        "weather",
        &weather_model(wx(now, cfg.stale_after_secs as i64 + 1, Sky::Clear)),
    )
    .expect("stale reading still shows");
    assert_eq!(stale.fg, col(S::Ghost));
    assert_eq!(stale.text, fresh.text, "staleness changes tone, not text");

    // Expired: gone. A widget showing last Tuesday's sun is worse than none.
    assert!(
        masthead_widget(
            "weather",
            &weather_model(wx(now, cfg.hard_expiry_secs as i64 + 1, Sky::Clear)),
        )
        .is_none()
    );
}

#[test]
fn the_weather_widget_is_ascii_on_an_ascii_terminal() {
    let now = wall_clock().timestamp();
    crate::caps::test_override::with_unicode(thegn_core::termcaps::UnicodeLevel::Ascii, || {
        for sky in thegn_core::weather::Sky::ALL {
            let w = masthead_widget("weather", &weather_model(wx(now, 0, *sky)))
                .expect("a fresh reading renders");
            // `°` is the one non-ASCII byte allowed through: `fmt_temp` writes
            // it as plain Latin-1 text, not as a caps glyph, exactly as the
            // `temp` widget does. Everything the glyph set contributes must
            // degrade.
            assert!(
                w.text.replace('\u{00b0}', "").is_ascii(),
                "{sky:?} widget is not ASCII under Ascii caps: {:?}",
                w.text
            );
        }
    });
}

#[test]
fn weather_sheds_right_after_date() {
    let parts: Vec<(String, usize)> = [
        ("cpu", 7),
        ("mem", 11),
        ("weather", 8),
        ("date", 10),
        ("clock", 5),
    ]
    .into_iter()
    .map(|(id, w)| (id.to_string(), w))
    .collect();
    let all = fit_stats_cluster(&parts, 200);
    assert_eq!(all.len(), 5);

    // `date` first — the clock beside it carries the same information.
    let full = cluster_width(&parts, &all);
    let no_date = fit_stats_cluster(&parts, full - 1);
    assert!(!no_date.iter().any(|&i| parts[i].0 == "date"));
    assert!(
        no_date.iter().any(|&i| parts[i].0 == "weather"),
        "weather outlives date by one step"
    );

    // …then weather, which the user opted into and which therefore outlives
    // uptime/load/freq — but is still not cpu.
    let tighter = cluster_width(&parts, &no_date);
    let no_weather = fit_stats_cluster(&parts, tighter - 1);
    assert!(!no_weather.iter().any(|&i| parts[i].0 == "weather"));
    assert!(no_weather.iter().any(|&i| parts[i].0 == "clock"));
    assert!(no_weather.iter().any(|&i| parts[i].0 == "cpu"));
}

#[test]
fn net_widget_uses_configured_medium_glyphs_in_auto_mode() {
    use thegn_core::config::{NetIconsConfig, StatsConfig};
    use thegn_metrics::NetMedium;

    let glyphs = crate::caps::active_glyphs();
    let mut model = FrameModel {
        stats_icons: StatsConfig {
            net_icons: NetIconsConfig {
                wifi: String::new(),
                ethernet: "ETH".into(),
                generic: "?".into(),
            },
            ..StatsConfig::default()
        },
        ..FrameModel::default()
    };
    model.stats.net_bps = Some((1536, 1024));

    model.stats.net_medium = NetMedium::Ethernet;
    assert!(
        masthead_widget("net", &model)
            .unwrap()
            .text
            .starts_with("ETH")
    );
    model.stats.net_medium = NetMedium::Wifi;
    assert!(
        masthead_widget("net", &model)
            .unwrap()
            .text
            .starts_with(glyphs.net_wifi)
    );
    model.stats.net_medium = NetMedium::Unknown;
    assert!(
        masthead_widget("net", &model)
            .unwrap()
            .text
            .starts_with('?')
    );

    model.stats_icons.net_icons.ethernet = "  \t".into();
    model.stats.net_medium = NetMedium::Ethernet;
    assert!(
        masthead_widget("net", &model)
            .unwrap()
            .text
            .starts_with(glyphs.net_wired)
    );
}

#[test]
fn fixed_net_icon_overrides_per_medium_glyphs() {
    use thegn_core::config::{NetIconsConfig, StatsConfig};
    use thegn_metrics::NetMedium;

    let mut model = FrameModel {
        stats_icons: StatsConfig {
            net_icon: "NET".into(),
            net_icons: NetIconsConfig {
                ethernet: "ETH".into(),
                ..NetIconsConfig::default()
            },
            ..StatsConfig::default()
        },
        ..FrameModel::default()
    };
    model.stats.net_bps = Some((1536, 1024));
    model.stats.net_medium = NetMedium::Ethernet;
    assert!(
        masthead_widget("net", &model)
            .unwrap()
            .text
            .starts_with("NET")
    );
}

#[test]
fn panel_hit_at_resolves_main_column_drill_click() {
    use crate::layout::PanelWidth;
    use crate::panel::gitui::GitView;
    use crate::panel::{CommitRow, PanelHit, PanelTab, PanelUi, Section};

    let rect = Rect {
        x: 7,
        y: 4,
        cols: 120,
        rows: 40,
    };
    let mut model = panel_model();
    model.panel.commits = vec![CommitRow {
        sha: "abcdef0123456789".into(),
        short: "abcdef0".into(),
        subject: "feat: click drill row".into(),
        author: "Author".into(),
        date: 1_700_000_000,
        refs: String::new(),
        parents: vec![],
    }];
    let mut ui = PanelUi {
        width: PanelWidth::Full,
        open: Section::Commits,
        tab: PanelTab::Git,
        ..Default::default()
    };
    ui.git.focus = GitView::CommitFiles;
    ui.git.drilled_commit = Some(model.panel.commits[0].sha.clone());
    ui.git.commit_files_load = crate::panel::gitui::DocLoad::Ready;
    ui.git.commit_files = vec![("src/a.rs".into(), 2, 1)];

    let frame =
        crate::panel::frame::build_panel(&model, &ui, rect.cols, rect.rows, model.panel_focused);
    let drill = frame
        .col_hits
        .iter()
        .find(|span| span.hit == PanelHit::GitDrill(0))
        .expect("real panel frame contains the drilled file row");
    let main_x = rect.x + drill.cols.start;
    let side = frame
        .col_hits
        .iter()
        .find(|span| span.row == drill.row && span.cols.end <= drill.cols.start);
    let side_hit = side.map(|span| span.hit);
    assert!(side_hit.is_some(), "Commits row 0 has a side-column hit");
    let side_x = rect.x + side.map_or(0, |span| span.cols.start);
    let divider_x = rect.x + drill.cols.start - 1;
    let click_y = rect.y + drill.row;

    assert_eq!(
        panel_hit_at(&model, &ui, rect, main_x, click_y),
        Some(PanelHit::GitDrill(0))
    );
    assert_eq!(panel_hit_at(&model, &ui, rect, side_x, click_y), side_hit);
    assert_eq!(panel_hit_at(&model, &ui, rect, divider_x, click_y), None);
}

#[test]
fn panel_column_at_splits_the_zone() {
    use crate::layout::PanelWidth;
    use crate::panel::frame::PanelColumn;
    use crate::panel::gitui::GitView;
    use crate::panel::{CommitRow, PanelHit, PanelTab, PanelUi, Section};

    let rect = Rect {
        x: 7,
        y: 4,
        cols: 120,
        rows: 40,
    };
    let mut model = panel_model();
    model.panel.commits = vec![CommitRow {
        sha: "abcdef0123456789".into(),
        short: "abcdef0".into(),
        subject: "feat: column zone".into(),
        author: "Author".into(),
        date: 1_700_000_000,
        refs: String::new(),
        parents: vec![],
    }];
    let mut ui = PanelUi {
        width: PanelWidth::Full,
        open: Section::Commits,
        tab: PanelTab::Git,
        ..Default::default()
    };
    ui.git.focus = GitView::CommitFiles;
    ui.git.drilled_commit = Some(model.panel.commits[0].sha.clone());
    ui.git.commit_files_load = crate::panel::gitui::DocLoad::Ready;
    ui.git.commit_files = vec![("src/a.rs".into(), 2, 1)];
    let frame = crate::panel::frame::build_panel(&model, &ui, rect.cols, rect.rows, true);
    let zone = frame
        .col_zone
        .expect("Full git panel has a two-column zone");
    let drill = frame
        .col_hits
        .iter()
        .find(|span| span.hit == PanelHit::GitDrill(0))
        .expect("commit files row is in the main column");

    assert_eq!(
        panel_column_at(
            &model,
            &ui,
            rect,
            rect.x + zone.side.start,
            rect.y + drill.row
        ),
        Some(PanelColumn::Side)
    );
    assert_eq!(
        panel_column_at(
            &model,
            &ui,
            rect,
            rect.x + zone.main.start,
            rect.y + drill.row
        ),
        Some(PanelColumn::Main)
    );
    assert_eq!(
        panel_column_at(
            &model,
            &ui,
            rect,
            rect.x + zone.side.end,
            rect.y + drill.row
        ),
        None
    );
    assert_eq!(panel_column_at(&model, &ui, rect, rect.x, rect.y), None);
}

/// The event loop's panel wheel routing must swallow the gesture while the
/// panel frame is replaced by the skeleton or an error. A hidden Full Changes
/// main column used to resolve to no column and fall through to legacy
/// section scrolling, walking the section behind the message.
#[test]
fn panel_wheel_route_consumes_hidden_frames_and_routes_visible_ones() {
    use crate::layout::PanelWidth;
    use crate::panel::frame::PanelColumn;
    use crate::panel::gitui::GitWheel;
    use crate::panel::{PanelTab, PanelUi, Section};

    let rect = Rect {
        x: 0,
        y: 0,
        cols: 120,
        rows: 40,
    };
    let model = panel_model();
    let ui = PanelUi {
        width: PanelWidth::Full,
        open: Section::Changes,
        tab: PanelTab::Git,
        ..Default::default()
    };
    let frame = crate::panel::frame::build_panel(&model, &ui, rect.cols, rect.rows, true);
    let zone = frame
        .col_zone
        .expect("Full Changes frame has a two-column zone");
    let main_x = rect.x + zone.main.start;
    let side_x = rect.x + zone.side.start;
    let row_y = rect.y + zone.rows.start;

    assert_eq!(
        panel_column_at(&model, &ui, rect, main_x, row_y),
        Some(PanelColumn::Main)
    );
    assert_eq!(
        panel_wheel_route(&model, &ui, rect, main_x, row_y),
        PanelWheelRoute::Git(GitWheel::Ignore),
        "the Changes home main column ignores the wheel on a painted frame"
    );
    assert_eq!(
        panel_wheel_route(&model, &ui, rect, side_x, row_y),
        PanelWheelRoute::Git(GitWheel::Legacy),
        "the side column keeps its legacy wheel fallthrough on a painted frame"
    );

    let errored = FrameModel {
        panel_error: Some("cold switch failed".into()),
        ..model.clone()
    };
    let pending = FrameModel {
        panel_pending: true,
        ..model.clone()
    };
    for hidden in [&errored, &pending] {
        assert_eq!(panel_column_at(hidden, &ui, rect, main_x, row_y), None);
        assert_eq!(
            panel_wheel_route(hidden, &ui, rect, main_x, row_y),
            PanelWheelRoute::Consume,
            "a hidden frame consumes the wheel instead of falling back to Legacy"
        );
    }

    // The hidden-frame guard also precedes the file-preview dispatch.
    let mut preview_ui = PanelUi {
        open: Section::Files,
        ..Default::default()
    };
    preview_ui.file_preview = Some(crate::panel::FilePreview::default());
    assert_eq!(
        panel_wheel_route(&model, &preview_ui, rect, main_x, row_y),
        PanelWheelRoute::Preview
    );
    assert_eq!(
        panel_wheel_route(&errored, &preview_ui, rect, main_x, row_y),
        PanelWheelRoute::Consume
    );
    assert_eq!(
        panel_wheel_route(&pending, &preview_ui, rect, main_x, row_y),
        PanelWheelRoute::Consume
    );
}

#[test]
fn panel_drill_drag_hit_clamps_into_main_column() {
    use crate::layout::PanelWidth;
    use crate::panel::gitui::GitView;
    use crate::panel::{BlameRow, CommitRow, PanelHit, PanelTab, PanelUi, Section};

    let rect = Rect {
        x: 7,
        y: 4,
        cols: 120,
        rows: 40,
    };
    let mut model = panel_model();
    model.panel.commits = vec![CommitRow {
        sha: "abcdef0123456789".into(),
        short: "abcdef0".into(),
        subject: "feat: drag zone".into(),
        author: "Author".into(),
        date: 1_700_000_000,
        refs: String::new(),
        parents: vec![],
    }];
    let mut ui = PanelUi {
        width: PanelWidth::Full,
        open: Section::Commits,
        tab: PanelTab::Git,
        ..Default::default()
    };
    ui.git.focus = GitView::CommitFiles;
    ui.git.drilled_commit = Some(model.panel.commits[0].sha.clone());
    ui.git.commit_files_load = crate::panel::gitui::DocLoad::Ready;
    ui.git.commit_files = vec![("src/a.rs".into(), 2, 1)];
    let frame = crate::panel::frame::build_panel(&model, &ui, rect.cols, rect.rows, true);
    let drill = frame
        .col_hits
        .iter()
        .find(|span| span.hit == PanelHit::GitDrill(0))
        .expect("commit files row is in the main column");
    assert_eq!(
        panel_drill_drag_hit(&model, &ui, rect, rect.x, rect.y + drill.row).map(|d| d.0),
        Some(0),
        "a side-column drag sample clamps horizontally into the main drill"
    );

    ui.git.focus = GitView::Blame;
    ui.git.blame_rows = (0..100)
        .map(|index| BlameRow {
            sha: "abcdef0".into(),
            author: "Author".into(),
            date: 1_700_000_000,
            lineno: index + 1,
            content: format!("line {index}"),
        })
        .collect();
    let frame = crate::panel::frame::build_panel(&model, &ui, rect.cols, rect.rows, true);
    let zone = frame.col_zone.expect("Blame frame has a fused zone");
    let last = frame
        .col_hits
        .iter()
        .find(|span| span.row == zone.rows.end - 1)
        .expect("last visible blame row is draggable");
    assert_eq!(
        panel_drill_drag_hit(&model, &ui, rect, rect.x, rect.y + zone.rows.end + 10).map(|d| d.0),
        match last.hit {
            PanelHit::GitDrill(index) => Some(index),
            _ => None,
        }
    );

    ui.width = PanelWidth::Half;
    let narrow = crate::panel::frame::build_panel(&model, &ui, 60, rect.rows, true);
    assert!(narrow.col_zone.is_none());
    let narrow_drill = narrow
        .rows
        .iter()
        .enumerate()
        .find_map(|(row, panel_row)| match panel_row.hit {
            Some(PanelHit::GitDrill(index)) => Some((row, index)),
            _ => None,
        })
        .expect("stacked Half frame has a drill row");
    assert_eq!(
        panel_drill_drag_hit(
            &model,
            &ui,
            Rect { cols: 60, ..rect },
            rect.x,
            rect.y + narrow_drill.0,
        )
        .map(|d| d.0),
        Some(narrow_drill.1)
    );
}

#[test]
fn panel_drill_drag_hit_reports_overflow() {
    use crate::layout::PanelWidth;
    use crate::panel::gitui::GitView;
    use crate::panel::{BlameRow, CommitRow, PanelHit, PanelTab, PanelUi, Section};

    let rect = Rect {
        x: 7,
        y: 4,
        cols: 120,
        rows: 40,
    };
    let mut model = panel_model();
    model.panel.commits = vec![CommitRow {
        sha: "abcdef0123456789".into(),
        short: "abcdef0".into(),
        subject: "feat: drag zone".into(),
        author: "Author".into(),
        date: 1_700_000_000,
        refs: String::new(),
        parents: vec![],
    }];
    let mut ui = PanelUi {
        width: PanelWidth::Full,
        open: Section::Commits,
        tab: PanelTab::Git,
        ..Default::default()
    };
    ui.git.focus = GitView::Blame;
    ui.git.blame_rows = (0..100)
        .map(|index| BlameRow {
            sha: "abcdef0".into(),
            author: "Author".into(),
            date: 1_700_000_000,
            lineno: index + 1,
            content: format!("line {index}"),
        })
        .collect();
    let frame = crate::panel::frame::build_panel(&model, &ui, rect.cols, rect.rows, true);
    let zone = frame.col_zone.expect("Blame frame has a fused zone");
    assert!(zone.rows.start > 0);
    let drills: Vec<_> = frame
        .col_hits
        .iter()
        .filter_map(|span| match span.hit {
            PanelHit::GitDrill(index) if zone.rows.contains(&span.row) => Some((span.row, index)),
            _ => None,
        })
        .collect();
    let (top_row, top_index) = drills.first().copied().expect("visible top drill row");
    let (bottom_row, bottom_index) = drills.last().copied().expect("visible bottom drill row");
    assert_eq!(
        panel_drill_drag_hit(&model, &ui, rect, rect.x, rect.y + zone.rows.end + 1),
        Some((bottom_index, crate::panel::gitui::DragOverflow::Below(2)))
    );
    assert_eq!(
        panel_drill_drag_hit(&model, &ui, rect, rect.x, rect.y),
        Some((
            top_index,
            crate::panel::gitui::DragOverflow::Above(zone.rows.start)
        ))
    );
    assert_eq!(
        panel_drill_drag_hit(&model, &ui, rect, rect.x, rect.y + top_row),
        Some((top_index, crate::panel::gitui::DragOverflow::Inside))
    );
    assert!(zone.rows.contains(&bottom_row));

    let path = "src/a.rs";
    let diff = concat!(
        "diff --git a/src/a.rs b/src/a.rs\n",
        "index 1111111..2222222 100644\n",
        "--- a/src/a.rs\n",
        "+++ b/src/a.rs\n",
        "@@ -1,1 +1,2 @@\n old\n+new\n",
    );
    let doc = crate::panel::staging::build(path, diff);
    let mut stage_ui = PanelUi {
        width: PanelWidth::Full,
        open: Section::Changes,
        tab: PanelTab::Git,
        ..Default::default()
    };
    stage_ui.git.focus = GitView::Staging;
    stage_ui.git.staging = Some(crate::panel::gitui::StagingUi::new(path));
    stage_ui.git.stage_doc = Some(crate::panel::gitui::StageDocState {
        path: path.into(),
        pane: crate::panel::gitui::StagePane::Unstaged,
        doc,
        diff: diff.into(),
    });
    let stage_frame =
        crate::panel::frame::build_panel(&model, &stage_ui, rect.cols, rect.rows, true);
    let stage_zone = stage_frame
        .col_zone
        .expect("Staging frame has a fused zone");
    let first_drill = stage_frame
        .col_hits
        .iter()
        .filter(|span| {
            stage_zone.rows.contains(&span.row) && matches!(span.hit, PanelHit::GitDrill(_))
        })
        .min_by_key(|span| span.row)
        .expect("staging has a visible drill row after its path header");
    let first_index = match first_drill.hit {
        PanelHit::GitDrill(index) => index,
        _ => unreachable!("filtered to git drill hits"),
    };
    assert_eq!(
        panel_drill_drag_hit(&model, &stage_ui, rect, rect.x, rect.y),
        Some((
            first_index,
            crate::panel::gitui::DragOverflow::Above(stage_zone.rows.start)
        )),
        "an above-zone drag finds the first drill line past the staging path header"
    );
}

#[test]
fn statusbar_media_badge_marks_a_stale_snapshot() {
    let model = FrameModel {
        panel: crate::panel::PanelData {
            media: Some(thegn_core::media::MediaState {
                player: "mpv".into(),
                title: "Song".into(),
                state: thegn_core::media::PlaybackState::Playing,
                ..Default::default()
            }),
            ..Default::default()
        },
        media_stale: true,
        ..Default::default()
    };
    let badge = statusbar_items(&model)
        .into_iter()
        .find(|(id, _)| *id == BarItemId::Badge(BarBadge::Media))
        .expect("playing media has a statusbar badge");
    let text: String = badge
        .1
        .iter()
        .map(|segment| segment.text.as_str())
        .collect();
    assert!(text.contains("stale"), "stale badge text: {text:?}");
}

#[test]
fn statusbar_media_badge_fresh_has_no_stale_marker() {
    // Positive control: a fresh snapshot must keep the existing badge text.
    let model = FrameModel {
        panel: crate::panel::PanelData {
            media: Some(thegn_core::media::MediaState {
                player: "mpv".into(),
                title: "Song".into(),
                state: thegn_core::media::PlaybackState::Playing,
                ..Default::default()
            }),
            ..Default::default()
        },
        media_stale: false,
        ..Default::default()
    };
    let badge = statusbar_items(&model)
        .into_iter()
        .find(|(id, _)| *id == BarItemId::Badge(BarBadge::Media))
        .expect("playing media has a statusbar badge");
    let text: String = badge
        .1
        .iter()
        .map(|segment| segment.text.as_str())
        .collect();
    assert!(!text.contains("stale"), "fresh badge text: {text:?}");
}

fn fleet_snap(
    rows: usize,
    total_hourly: f64,
    unpriced: usize,
    orphans: usize,
) -> crate::fleet_read::FleetSnapshot {
    use thegn_core::placement::fleet_cost::{FleetCost, FleetRow, FleetView};
    crate::fleet_read::FleetSnapshot {
        generated_ms: 0,
        view: FleetView {
            rows: (0..rows)
                .map(|i| FleetRow {
                    id: format!("vm-{i}"),
                    ..FleetRow::default()
                })
                .collect(),
            orphans,
            ..FleetView::default()
        },
        cost: FleetCost {
            total_hourly,
            unpriced,
            ..FleetCost::default()
        },
        ai: Default::default(),
        workers: Default::default(),
    }
}

#[test]
fn fleet_widget_shows_sprites_usage_spend_as_an_estimate() {
    use thegn_core::placement::fleet_cost::SpritesSpend;
    // Unrecorded sprites listed, burn estimated from usage: shown with `est.`.
    let mut snap = fleet_snap(1, 0.0, 0, 0);
    snap.cost.total_hourly = 0.12;
    snap.cost.sprites = Some(SpritesSpend {
        today_usd: 0.5,
        burn_usd_per_hour: 0.12,
        unrecorded: 1,
        ..SpritesSpend::default()
    });
    assert_eq!(
        fleet_widget(&snap, false),
        Some(("$0.12/h est.".to_string(), false))
    );
    // Billed today with nothing burning now: still on the bar, no `est.`.
    let mut idle = fleet_snap(0, 0.0, 0, 0);
    idle.cost.sprites = Some(SpritesSpend {
        today_usd: 0.5,
        ..SpritesSpend::default()
    });
    assert_eq!(
        fleet_widget(&idle, false),
        Some(("$0.00/h".to_string(), false))
    );
}

/// THE-3460: an incomplete Sprites usage window makes the bar figure a lower
/// bound (`≥`), so a partial read is never shown as the whole burn.
#[test]
fn fleet_widget_marks_a_partial_sprites_window_as_a_lower_bound() {
    use thegn_core::placement::fleet_cost::SpritesSpend;
    let mut snap = fleet_snap(1, 0.0, 0, 0);
    snap.cost.total_hourly = 0.12;
    snap.cost.sprites = Some(SpritesSpend {
        today_usd: 0.5,
        burn_usd_per_hour: 0.12,
        partial: true,
        ..SpritesSpend::default()
    });
    assert_eq!(
        fleet_widget(&snap, false),
        Some(("≥$0.12/h est.".to_string(), false))
    );
}

#[test]
fn fleet_widget_keeps_zero_partial_sprites_usage_visible_without_fleet_rows() {
    use thegn_core::placement::fleet_cost::SpritesSpend;
    let mut snap = fleet_snap(0, 0.0, 0, 0);
    snap.cost.sprites = Some(SpritesSpend {
        partial: true,
        ..SpritesSpend::default()
    });
    assert_eq!(
        fleet_widget(&snap, true),
        Some(("≥$0.00/h".to_string(), false))
    );
}

#[test]
fn fleet_widget_rounds_partial_burn_down_to_a_lower_bound() {
    use thegn_core::placement::fleet_cost::SpritesSpend;
    let mut snap = fleet_snap(1, 0.004, 0, 0);
    snap.cost.sprites = Some(SpritesSpend {
        burn_usd_per_hour: 0.004,
        partial: true,
        ..SpritesSpend::default()
    });
    assert_eq!(
        fleet_widget(&snap, false),
        Some(("≥$0.00/h est.".to_string(), false))
    );

    snap.cost.total_hourly = 0.116;
    snap.cost.sprites = Some(SpritesSpend {
        burn_usd_per_hour: 0.116,
        partial: true,
        ..SpritesSpend::default()
    });
    assert_eq!(
        fleet_widget(&snap, false),
        Some(("≥$0.11/h est.".to_string(), false))
    );
}

#[test]
fn fleet_widget_shows_worker_spend_today_and_marks_stale_reports() {
    use thegn_core::worker_budget::WorkerSpend;
    let mut snap = fleet_snap(0, 0.0, 0, 0);
    snap.workers = WorkerSpend {
        today_usd: 1.5,
        metered_today_usd: 1.5,
        stale: false,
    };
    assert_eq!(
        fleet_widget(&snap, false),
        Some(("$0.00/h wk $1.50".to_string(), false))
    );
    snap.workers.stale = true;
    assert_eq!(
        fleet_widget(&snap, false).map(|(t, _)| t),
        Some("$0.00/h wk ≥ $1.50".to_string())
    );
    snap.workers.today_usd = 0.0;
    assert_eq!(
        fleet_widget(&snap, false).map(|(t, _)| t),
        Some("$0.00/h wk ≥ $0.00".to_string())
    );
}

#[test]
fn fleet_widget_includes_metered_ai_burn() {
    let ai = |burn: f64| thegn_core::proxy::stats::AiSpend {
        burn_hourly: burn,
        ..Default::default()
    };
    // AI alone keeps the meter on the bar with no VMs at all.
    let mut snap = fleet_snap(0, 0.0, 0, 0);
    assert_eq!(fleet_widget(&snap, false), None);
    snap.ai = ai(0.25);
    assert_eq!(
        fleet_widget(&snap, false),
        Some(("$0.25/h".to_string(), false))
    );
    // VM and AI burn are summed.
    let mut both = fleet_snap(1, 0.5, 0, 0);
    both.ai = ai(0.25);
    assert_eq!(
        fleet_widget(&both, false).map(|(t, _)| t),
        Some("$0.75/h".to_string())
    );
    // The zero-hide rule applies to the total: zero VM + zero AI stays hidden.
    let mut zero = fleet_snap(1, 0.0, 0, 0);
    zero.ai = ai(0.0);
    assert_eq!(fleet_widget(&zero, false), None);
}

#[test]
fn fleet_widget_text_and_tone() {
    // No snapshot: absent (the default-listed id takes no columns).
    assert!(masthead_widget("fleet", &FrameModel::default()).is_none());
    // Nothing listed, nothing burning: absent.
    assert_eq!(fleet_widget(&fleet_snap(0, 0.0, 0, 0), true), None);
    // Burn, two decimals, quiet tone.
    assert_eq!(
        fleet_widget(&fleet_snap(2, 0.456, 0, 0), false),
        Some(("$0.46/h".to_string(), false))
    );
    // Listed but all stopped: a zero burn is hidden by default, and shown
    // once `[bars] fleet_always_show` is on.
    assert_eq!(fleet_widget(&fleet_snap(1, 0.0, 0, 0), false), None);
    assert_eq!(
        fleet_widget(&fleet_snap(1, 0.0, 0, 0), true),
        Some(("$0.00/h".to_string(), false))
    );
    // Sub-cent floor.
    assert_eq!(
        fleet_widget(&fleet_snap(1, 0.004, 0, 0), false).map(|(t, _)| t),
        Some("<$0.01/h".to_string())
    );
    // Unpriced rows are counted after the burn.
    assert_eq!(
        fleet_widget(&fleet_snap(3, 1.0, 2, 0), false).map(|(t, _)| t),
        Some("$1.00/h +2".to_string())
    );
    // An orphan warns: amber tone plus the warn mark.
    let (text, warn) = fleet_widget(&fleet_snap(1, 0.5, 0, 1), false).unwrap();
    assert!(warn);
    assert!(text.starts_with("$0.50/h "), "{text}");
    assert!(text.ends_with(crate::caps::active_glyphs().warn), "{text}");
    // A recorded-but-missing VM warns even with nothing listed.
    let mut missing = fleet_snap(0, 0.0, 0, 0);
    missing
        .view
        .missing
        .push(thegn_core::placement::fleet_cost::RecordedSandbox {
            worktree: "/wt/gone".into(),
            provider: "fly".into(),
            env: "e".into(),
            id: "tg-gone".into(),
        });
    assert_eq!(fleet_widget(&missing, false).map(|(_, w)| w), Some(true));
    // A budget breach warns; the text is unchanged apart from the warn mark.
    let mut over = fleet_snap(2, 3.2, 0, 0);
    assert_eq!(
        fleet_widget(&over, false),
        Some(("$3.20/h".to_string(), false))
    );
    over.cost
        .budget
        .push(thegn_core::placement::fleet_cost::BudgetBreach {
            provider: "fly".into(),
            level: thegn_core::placement::fleet_cost::BudgetLevel::Warn,
            hourly: 3.2,
            limit: 3.0,
        });
    assert_eq!(
        fleet_widget(&over, false),
        Some((
            format!("$3.20/h {}", crate::caps::active_glyphs().warn),
            true
        ))
    );

    // Through the masthead arm: dim normally, amber on a warning.
    let mut model = FrameModel {
        fleet: Some(std::sync::Arc::new(fleet_snap(1, 0.5, 0, 0))),
        ..FrameModel::default()
    };
    let quiet = masthead_widget("fleet", &model).unwrap();
    assert_eq!(quiet.text, "$0.50/h");
    assert_eq!(quiet.fg, col(S::Dim));
    model.fleet = Some(std::sync::Arc::new(fleet_snap(1, 0.5, 0, 1)));
    let loud = masthead_widget("fleet", &model).unwrap();
    assert_eq!(loud.fg, level_color(Level::Warn));
}

#[test]
fn fleet_widget_not_amber_for_down_and_unrecorded_only() {
    let mut snap = fleet_snap(1, 0.0, 0, 0);
    snap.view.rows[0].unrecorded = true;
    snap.view.unrecorded = 1;
    snap.view
        .down
        .push(thegn_core::placement::fleet_cost::RecordedSandbox {
            worktree: "/wt/down".into(),
            provider: "fly".into(),
            env: "e".into(),
            id: "tg-down".into(),
        });
    assert_eq!(
        fleet_widget(&snap, true),
        Some(("$0.00/h".to_string(), false))
    );
    assert_eq!(fleet_widget(&snap, false), None);
}

#[test]
fn fleet_zero_burn_render_hidden_at_each_width_unless_always_show() {
    // Listed VMs, all stopped: the zero `$/h` meter is absent from the masthead
    // at every width by default, and comes back with `fleet_always_show`.
    let render = |always_show: bool, cols: usize| {
        let chrome = layout::compute(cols, 10, false, false);
        let model = FrameModel {
            fleet: Some(std::sync::Arc::new(fleet_snap(1, 0.0, 0, 0))),
            stats: thegn_metrics::StatsSnapshot {
                cpu_pct: Some(12),
                ..Default::default()
            },
            bars: thegn_core::config::BarsConfig {
                top_right: vec!["cpu".into(), "fleet".into(), "clock".into()],
                fleet_always_show: always_show,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut s = Surface::new(cols, 10);
        draw_masthead(&mut s, &chrome, &model);
        lines(&s)[0].clone()
    };
    for cols in [200usize, 120, 80, 60] {
        let hidden = render(false, cols);
        assert!(!hidden.contains("$0.00/h"), "{cols} cols: {hidden:?}");
    }
    for cols in [200usize, 120] {
        let shown = render(true, cols);
        assert!(shown.contains("$0.00/h"), "{cols} cols: {shown:?}");
    }
}

#[test]
fn fleet_sheds_after_weather_and_before_uptime() {
    let parts: Vec<(String, usize)> = [("cpu", 7), ("uptime", 6), ("fleet", 8), ("weather", 6)]
        .into_iter()
        .map(|(id, w)| (id.to_string(), w))
        .collect();
    let all = fit_stats_cluster(&parts, 200);
    let names =
        |kept: &[usize]| -> Vec<String> { kept.iter().map(|&i| parts[i].0.clone()).collect() };
    let no_weather = fit_stats_cluster(&parts, cluster_width(&parts, &all) - 1);
    assert_eq!(names(&no_weather), ["cpu", "uptime", "fleet"]);
    let no_fleet = fit_stats_cluster(&parts, cluster_width(&parts, &no_weather) - 1);
    assert_eq!(names(&no_fleet), ["cpu", "uptime"]);
}

fn width_chip_rect() -> Rect {
    Rect {
        x: 5,
        y: 3,
        cols: 60,
        rows: 40,
    }
}

#[test]
fn panel_width_chip_click_expands_and_tab_click_stays_a_tab() {
    use crate::panel::{PanelHit, PanelTab, PanelUi, Section};

    let rect = width_chip_rect();
    let model = panel_model();
    let ui = PanelUi {
        open: Section::Changes,
        tab: PanelTab::Git,
        ..Default::default()
    };
    let frame =
        crate::panel::frame::build_panel(&model, &ui, rect.cols, rect.rows, model.panel_focused);
    let mut surface = Surface::new(rect.x + rect.cols, rect.y + rect.rows);
    draw_panel(&mut surface, rect, &model, &ui);
    let painted: Vec<char> = surface
        .screen_chars_to_string()
        .lines()
        .nth(rect.y)
        .unwrap_or_default()
        .chars()
        .collect();
    let chip = frame
        .col_hits
        .iter()
        .find(|c| c.row == 0)
        .expect("the tab row carries the width chip");
    let rendered_row = match &frame.rows[0].line {
        crate::seg::Line::Segs(segs) => segs
            .iter()
            .map(|seg| seg.text.as_str())
            .collect::<Vec<_>>()
            .concat(),
        line => panic!("expected tab row segments, got {line:?}"),
    };
    let expected_chip: Vec<char> = rendered_row
        .chars()
        .skip(chip.cols.start)
        .take(chip.cols.end - chip.cols.start)
        .collect();
    assert_eq!(
        painted.get(rect.x + chip.cols.start..rect.x + chip.cols.end),
        Some(expected_chip.as_slice()),
        "painted width chip at columns {:?}",
        chip.cols
    );
    for x in chip.cols.start..chip.cols.end {
        assert_eq!(
            panel_hit_at(&model, &ui, rect, rect.x + x, rect.y),
            Some(PanelHit::Expand)
        );
        assert_eq!(panel_tab_hit(&model, &ui, rect, rect.x + x, rect.y), None);
    }
    for (tab_cols, tab) in &frame.tab_spans {
        assert!(
            painted[rect.x + tab_cols.start..rect.x + tab_cols.end]
                .iter()
                .all(|cell| !cell.is_whitespace()),
            "painted panel tab {tab:?}"
        );
        for x in tab_cols.start..tab_cols.end {
            assert_eq!(panel_hit_at(&model, &ui, rect, rect.x + x, rect.y), None);
            assert_eq!(
                panel_tab_hit(&model, &ui, rect, rect.x + x, rect.y),
                Some(*tab)
            );
        }
    }
    let covered: Vec<bool> = (0..rect.cols)
        .map(|x| {
            frame.tab_spans.iter().any(|(span, _)| span.contains(&x)) || chip.cols.contains(&x)
        })
        .collect();
    for (x, covered) in covered.into_iter().enumerate() {
        if !covered {
            assert_eq!(panel_tab_hit(&model, &ui, rect, rect.x + x, rect.y), None);
            assert_eq!(panel_hit_at(&model, &ui, rect, rect.x + x, rect.y), None);
        }
    }
}

#[test]
fn panel_width_chip_click_works_at_full_non_git() {
    use crate::layout::PanelWidth;
    use crate::panel::{PanelHit, PanelTab, PanelUi, Section};

    let rect = width_chip_rect();
    let model = panel_model();
    let ui = PanelUi {
        width: PanelWidth::Full,
        open: Section::Logs,
        tab: PanelTab::System,
        ..Default::default()
    };
    let frame =
        crate::panel::frame::build_panel(&model, &ui, rect.cols, rect.rows, model.panel_focused);
    let chip = frame
        .col_hits
        .iter()
        .find(|c| c.row == 0)
        .expect("the Full tab row carries the width chip");
    assert_eq!(
        panel_hit_at(&model, &ui, rect, rect.x + chip.cols.start, rect.y),
        Some(PanelHit::Expand)
    );
    let x = rect.x + frame.tab_spans[0].0.start;
    assert_eq!(panel_hit_at(&model, &ui, rect, x, rect.y), None);
    assert_eq!(
        panel_tab_hit(&model, &ui, rect, x, rect.y),
        Some(frame.tab_spans[0].1)
    );
}

#[test]
fn panel_width_word_click_works_on_the_git_full_help_row() {
    use crate::layout::PanelWidth;
    use crate::panel::{PanelHit, PanelTab, PanelUi, Section};

    let rect = Rect {
        x: 2,
        y: 1,
        cols: 120,
        rows: 40,
    };
    let model = panel_model();
    let ui = PanelUi {
        width: PanelWidth::Full,
        open: Section::Changes,
        tab: PanelTab::Git,
        ..Default::default()
    };
    let frame =
        crate::panel::frame::build_panel(&model, &ui, rect.cols, rect.rows, model.panel_focused);
    let chip = frame
        .col_hits
        .iter()
        .find(|c| c.hit == PanelHit::Expand)
        .expect("the help row carries the width word");
    assert_eq!(
        panel_hit_at(
            &model,
            &ui,
            rect,
            rect.x + chip.cols.start,
            rect.y + chip.row
        ),
        Some(PanelHit::Expand)
    );
}

/// THE-3376: PR route markers are recognized at the URL suffix, even when a
/// valid repository path itself contains `pull` or a PR number.
#[test]
fn forge_repo_from_url_preserves_repository_segments_before_pr_suffix() {
    assert_eq!(
        forge_repo_from_url("https://gitlab.com/group/sub/project/-/merge_requests/7").as_deref(),
        Some("group/sub/project")
    );
    assert_eq!(
        forge_repo_from_url("https://gitlab.com/group/project/-/merge_requests/7").as_deref(),
        Some("group/project")
    );
    assert_eq!(
        forge_repo_from_url("https://github.com/owner/repo/pull/7").as_deref(),
        Some("owner/repo")
    );
    assert_eq!(
        forge_repo_from_url("https://github.com/owner/repo/issues/3").as_deref(),
        Some("owner/repo")
    );
    assert_eq!(
        forge_repo_from_url("https://gitlab.example/group/sub/pull/42/repo/-/merge_requests/7")
            .as_deref(),
        Some("group/sub/pull/42/repo")
    );
    assert_eq!(
        forge_repo_from_url("https://github.com/acme/pull/pull/7").as_deref(),
        Some("acme/pull")
    );
    assert_eq!(forge_repo_from_url("https://github.com/owner/pull/7"), None);
    assert_eq!(forge_repo_from_url("not a url"), None);
}

mod statusbar_fit_parity_tests {
    use super::*;
    use crate::seg::{Line, Tok, seg, seg_width};

    fn row(items: &[(BarItemId, Vec<crate::seg::Seg>)]) -> String {
        let (segs, _) = statusbar_right_layout(items, None);
        let width = seg_width(&segs);
        let mut surface = Surface::new(width, 1);
        crate::seg::draw_line(
            &mut surface,
            0,
            0,
            width,
            &Line::segs(segs),
            Tok::Slot(S::Panel),
        );
        surface.screen_chars_to_string().trim_end().to_string()
    }

    fn fixture() -> Vec<(BarItemId, Vec<crate::seg::Seg>)> {
        vec![
            (
                BarItemId::Widget("loc".into()),
                vec![seg(Tok::Slot(S::Dim), "12.3k LOC")],
            ),
            (
                BarItemId::Widget("status".into()),
                vec![seg(Tok::Slot(S::Dim), "A界BCDEFGHIJKLMNOPQRSTUVWXYZ")],
            ),
            (
                BarItemId::Badge(BarBadge::Persist),
                vec![crate::seg::Seg::chip(Tok::Slot(S::Dim), " ◆ ")],
            ),
        ]
    }

    #[test]
    fn terminal_fit_preserves_fitting_rows_and_widget_separators() {
        let items = fixture();
        let fitted = crate::statusbar_fit::fit(items, 80);
        assert_eq!(row(&fitted), "12.3k LOC │ A界BCDEFGHIJKLMNOPQRSTUVWXYZ  ◆");
    }

    #[test]
    fn terminal_fit_preserves_unicode_and_ascii_clipped_rows() {
        let items = fixture();
        crate::caps::test_override::with_unicode(thegn_core::termcaps::UnicodeLevel::Full, || {
            let fitted = crate::statusbar_fit::fit(items.clone(), 25);
            assert_eq!(row(&fitted), "A界BCDEFGHIJKLM…  ◆");
        });
        crate::caps::test_override::with_unicode(thegn_core::termcaps::UnicodeLevel::Ascii, || {
            let fitted = crate::statusbar_fit::fit(items, 25);
            assert_eq!(row(&fitted), "A界BCDEFGHIJK...  ◆");
        });
    }
}

#[test]
fn draw_center_tabs_lays_the_tab_strip_out_once_per_frame() {
    // The reduction pass in `layout_tab_chips` is the expensive part of the
    // strip; painting used to run it twice per frame (origin, then row).
    let model = FrameModel {
        tabs: (0..12)
            .map(|i| format!("tab-{i}-with-a-long-descriptive-title"))
            .collect(),
        active_tab: 3,
        ..Default::default()
    };
    let strip = Rect {
        x: 0,
        y: 0,
        cols: 80,
        rows: 1,
    };
    let mut painted = Surface::new(80, 1);
    TAB_CHIP_LAYOUTS.with(|n| n.set(0));
    draw_center_tabs(&mut painted, strip, &model);
    assert_eq!(TAB_CHIP_LAYOUTS.with(std::cell::Cell::get), 1);

    // The single-pass painter still paints exactly the row the shared builder
    // (and so the hit-test) describes.
    let chips = strip_chip_layout(&model, strip);
    let first = chips.first().expect("chips fit an 80-column strip");
    let mut expected = Surface::new(80, 1);
    fill(&mut expected, strip, col(S::Bg0));
    crate::seg::draw_line(
        &mut expected,
        first.x,
        strip.y,
        strip_chip_end(&model, strip).saturating_sub(first.x),
        &build_tab_chip_row(&model, strip).line(),
        crate::seg::Tok::Slot(S::Bg1),
    );
    assert_eq!(
        painted.screen_chars_to_string(),
        expected.screen_chars_to_string()
    );
}

#[test]
fn draw_statusbar_builds_the_right_cluster_once_per_frame() {
    let model = FrameModel {
        bars: thegn_core::config::BarsConfig {
            bottom_right: vec!["loc".into(), "status".into()],
            ..Default::default()
        },
        loc: Some(thegn_core::loc::LocReport::total_only(1234)),
        status: "saved".into(),
        zoomed: true,
        statusbar_focused: true,
        statusbar_sel: 1,
        ..Default::default()
    };
    for cols in [24usize, 60, 120] {
        let rect = Rect {
            x: 0,
            y: 0,
            cols,
            rows: 1,
        };
        let mut surface = Surface::new(cols, 1);
        STATUSBAR_ITEM_BUILDS.with(|n| n.set(0));
        draw_statusbar(&mut surface, rect, &model);
        assert_eq!(
            STATUSBAR_ITEM_BUILDS.with(std::cell::Cell::get),
            1,
            "{cols} cols"
        );

        // The budget the painter derives from its own (highlighted) cluster is
        // the one the left cluster's hit-test computes from scratch.
        let (right, _) = statusbar_right_layout(
            &statusbar_items_fitted(&model, cols),
            Some((1, col(S::Raise), col(S::Focus))),
        );
        assert_eq!(
            left_budget_for_right_width(cols, crate::seg::seg_width(&right)),
            statusbar_left_budget(&model, rect),
            "{cols} cols"
        );
    }
}
