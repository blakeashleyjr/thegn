use super::*;
use crate::apps::{ActiveApp, AppHost, AppSlot, SlotState};
use crate::center::{Dir, Grow};
use crate::chrome::FrameModel;
use crate::focus::{FocusState, Zone};
use crate::session::{Session, WorktreeGroup};

struct TestTile;

impl tg_kit::AppTile for TestTile {
    fn id(&self) -> &str {
        "test"
    }

    fn title(&self) -> String {
        "test".into()
    }

    fn pump(&mut self) -> bool {
        false
    }

    fn wants_redraw(&self) -> bool {
        false
    }

    fn handle_input(&mut self, _: tg_kit::InputEvent) -> tg_kit::InputResult {
        tg_kit::InputResult::Ignored
    }

    fn render(
        &mut self,
        _: tg_kit::ratatui::layout::Rect,
        _: &mut tg_kit::ratatui::buffer::Buffer,
    ) {
    }
}

struct Fixture {
    app: AppHost,
    panes: crate::panes::Panes,
    session: crate::session_handle::LocalSession,
    focus: FocusState,
    chrome: crate::layout::ChromeLayout,
    model: FrameModel,
    help: Option<crate::help::HelpOverlay>,
    drawer: Option<u32>,
    down: bool,
    selecting: bool,
    selection: Option<(u32, crate::copymode::Selection)>,
    dirty: bool,
    capture: bool,
    forwarded_capture: Option<(u32, Rect)>,
}

impl Fixture {
    fn new() -> Self {
        crate::caret::begin_frame();
        let mut group = WorktreeGroup::terminal("test");
        let tab = &mut group.tabs[0];
        tab.center = crate::center::CenterTree::single(1);
        tab.center.split(1, Dir::Row, 2);
        tab.focused_pane = 1;
        tab.grow = Grow::Maximized;
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut panes = crate::panes::Panes::new(tx);
        panes.insert_test_pane(1);
        panes.insert_test_pane(2);
        let mut slot = AppSlot::new("test", "test");
        slot.state = SlotState::Running(Box::new(TestTile));
        Self {
            app: AppHost::new(vec![slot]),
            panes,
            session: crate::session_handle::LocalSession::new(Session {
                worktrees: vec![group],
                ..Session::default()
            }),
            focus: FocusState {
                zone: Zone::Sidebar,
                locked: false,
            },
            chrome: crate::layout::compute(100, 40, false, false),
            model: FrameModel::default(),
            help: None,
            drawer: None,
            down: false,
            selecting: true,
            selection: Some((1, crate::copymode::Selection::new((0, 0)))),
            dirty: false,
            capture: false,
            forwarded_capture: None,
        }
    }

    fn bar(&self) -> Rect {
        let bars = crate::handlers::pane_zoom::displayed_tree(&self.session)
            .stack_bars(self.chrome.center);
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].0, 2);
        bars[0].1
    }

    fn press_bar(&mut self) -> MousePre {
        let bar = self.bar();
        self.press_at(bar.x, bar.y)
    }

    fn press_at(&mut self, x: usize, y: usize) -> MousePre {
        let m = MouseEvent {
            x: (x + 1) as u16,
            y: (y + 1) as u16,
            mouse_buttons: MouseButtons::LEFT,
            modifiers: Modifiers::NONE,
        };
        pre_dispatch(
            true,
            &mut None,
            &mut None,
            &mut None,
            &mut self.help,
            &m,
            x,
            y,
            true,
            100,
            40,
            &self.chrome,
            &self.model,
            &mut self.app,
            self.drawer,
            &mut self.forwarded_capture,
            &mut self.panes,
            &mut self.focus,
            &mut self.session,
            &mut None,
            &mut self.down,
            &mut self.selecting,
            &mut self.selection,
            &mut self.dirty,
            self.capture,
        )
    }

    fn assert_no_activation(&self) {
        assert_eq!(self.session.active_tab().unwrap().focused_pane, 1);
        assert_eq!(self.session.active_tab().unwrap().grow, Grow::Maximized);
        assert_eq!(self.focus.zone, Zone::Sidebar);
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        crate::caret::begin_frame();
    }
}

const SCREEN: Rect = Rect {
    x: 0,
    y: 0,
    cols: 120,
    rows: 24,
};

fn paint_base(surface: &mut termwiz::surface::Surface, screen: Rect) {
    crate::caret::begin_frame();
    crate::chrome::clear_frame(surface);
    let bg = crate::seg::Tok::Slot(crate::chrome::S::Bg0);
    let fg = crate::seg::Tok::Attr(termwiz::color::ColorAttribute::PaletteIndex(10));
    for row in screen.y..screen.y + screen.rows {
        crate::seg::draw_line(
            surface,
            screen.x,
            row,
            30.min(screen.cols),
            &crate::seg::Line::segs(vec![
                crate::seg::seg(fg, format!("pane {row:02} output ($ prompt)")).bold(),
            ]),
            bg,
        );
        crate::seg::draw_line(
            surface,
            screen.x + screen.cols.saturating_sub(4),
            row,
            4.min(screen.cols),
            &crate::seg::Line::segs(vec![crate::seg::seg(fg, "tail")]),
            bg,
        );
    }
}

fn assert_restored<T>(
    name: &str,
    overlay: T,
    key: &termwiz::input::KeyEvent,
    render: impl Fn(&mut T, &mut termwiz::surface::Surface, Rect),
    dismisses: impl FnOnce(&mut Option<T>, &mut bool, &termwiz::input::KeyEvent) -> bool,
) {
    use termwiz::surface::{CursorShape, CursorVisibility, Surface};
    let mut original = Surface::new(SCREEN.cols, SCREEN.rows);
    paint_base(&mut original, SCREEN);
    let pane_caret = Some((SCREEN.cols / 2, 10));
    original.add_changes(crate::wire::cursor_changes(
        pane_caret,
        CursorShape::Default,
    ));
    let mut front = original.clone();
    let mut scratch = original.clone();
    let present = |front: &mut Surface, scratch: &Surface| {
        let mut changes = front.diff_screens(scratch);
        let caret = crate::caret::resolve_frame(pane_caret);
        changes.extend(crate::wire::cursor_changes(caret, CursorShape::Default));
        front.add_changes(changes);
    };
    let visible_caret = |frame: &Surface| {
        (frame.cursor_visibility() == CursorVisibility::Visible).then(|| frame.cursor_position())
    };
    let mut overlay = Some(overlay);
    render(
        overlay.as_mut().expect("overlay starts open"),
        &mut scratch,
        SCREEN,
    );
    present(&mut front, &scratch);
    assert_ne!(
        front.screen_chars_to_string(),
        original.screen_chars_to_string(),
        "{name}"
    );
    assert!(!crate::caret::no_covers(), "{name} covers the base");
    assert_ne!(visible_caret(&front), pane_caret, "{name}");

    let mut dirty = false;
    assert!(
        dismisses(&mut overlay, &mut dirty, key),
        "{name} Escape dismissal"
    );
    assert!(overlay.is_none(), "{name} remains open after Escape");
    assert!(dirty, "{name} dismissal did not request redraw");
    paint_base(&mut scratch, SCREEN);
    if let Some(overlay) = overlay.as_mut() {
        render(overlay, &mut scratch, SCREEN);
    }
    present(&mut front, &scratch);
    assert_eq!(
        front.screen_chars_to_string(),
        original.screen_chars_to_string(),
        "{name}"
    );
    assert_eq!(visible_caret(&front), pane_caret, "{name}");
    assert!(
        crate::caret::no_covers(),
        "{name} left a cover after Escape"
    );
    for (row, (actual, expected)) in front
        .screen_cells()
        .into_iter()
        .zip(original.screen_cells())
        .enumerate()
    {
        assert_eq!(
            actual, expected,
            "{name} left stale cell attributes on row {row}"
        );
    }
}

fn assert_at(rendered: &str, name: &str, row: usize, col: usize, expected: &str) {
    let actual = rendered
        .lines()
        .nth(row)
        .unwrap_or_else(|| panic!("{name}: missing row {row} in frame:\n{rendered}"))
        .chars()
        .skip(col)
        .take(expected.chars().count())
        .collect::<String>();
    assert_eq!(actual, expected, "{name}: frame at row {row}, col {col}");
}

fn assert_base_visible(rendered: &str, name: &str, cols: usize) {
    assert_at(rendered, name, 0, 0, "pane 00");
    assert_at(rendered, name, 0, cols - 4, "tail");
}

fn assert_golden(
    session: &crate::search_everywhere::PaletteSession,
    width: usize,
    height: usize,
    contains: &[&str],
    excludes: &[&str],
) {
    let mut surface = termwiz::surface::Surface::new(width, height);
    paint_base(
        &mut surface,
        Rect {
            x: 0,
            y: 0,
            cols: width,
            rows: height,
        },
    );
    session.render(
        &mut surface,
        crate::compositor::Rect {
            x: 0,
            y: 0,
            cols: width,
            rows: height,
        },
    );
    let rendered = surface.screen_chars_to_string();
    for text in contains {
        assert!(
            rendered.contains(text),
            "expected {text:?} in frame:\n{rendered}"
        );
    }
    for text in excludes {
        assert!(
            !rendered.contains(text),
            "unexpected {text:?} in frame:\n{rendered}"
        );
    }
}

fn palette_fixture(
    items: Vec<crate::palette::PaletteItem>,
    query: &str,
) -> crate::search_everywhere::PaletteSession {
    let mut session = crate::search_everywhere::PaletteSession::new_main(items);
    for ch in query.chars() {
        session.push_char(ch);
    }
    session
}

#[test]
fn palette_empty_query_golden_frame() {
    let session = palette_fixture(
        vec![
            crate::palette::PaletteItem::new("new-pane", "New pane"),
            crate::palette::PaletteItem::new("tab:repo", "Worktree repo"),
        ],
        "",
    );
    assert_golden(
        &session,
        90,
        30,
        &["Actions", "New pane", "Worktrees and tabs", "Worktree repo"],
        &["Files"],
    );
}

#[test]
fn palette_new_pane_golden_frame_puts_action_first_without_help() {
    let session = palette_fixture(
        vec![
            crate::palette::PaletteItem::new("new-pane", "New pane"),
            crate::palette::PaletteItem::new("help:panes", "New pane guide")
                .with_source(thegn_core::palette_search::Source::Help),
        ],
        "new pane",
    );
    assert_golden(
        &session,
        90,
        30,
        &["Actions", "New pane"],
        &["Help", "New pane guide"],
    );
}

#[test]
fn palette_three_sections_golden_frame() {
    let session = palette_fixture(
        vec![
            crate::palette::PaletteItem::new("new-pane", "Needle action"),
            crate::palette::PaletteItem::new("tab:needle", "Needle worktree"),
            crate::palette::PaletteItem::new("open-file:needle.rs:1", "Needle file"),
        ],
        "needle",
    );
    assert_golden(
        &session,
        90,
        30,
        &["Actions", "Worktrees and tabs", "Files", "Needle file"],
        &[],
    );
}

#[test]
fn palette_help_prefix_golden_frame_has_help_only() {
    let session = palette_fixture(
        vec![
            crate::palette::PaletteItem::new("new-pane", "Split pane action"),
            crate::palette::PaletteItem::new("help:panes", "Split pane guide")
                .with_search("split pane documentation")
                .with_source(thegn_core::palette_search::Source::Help),
        ],
        "?split",
    );
    assert_golden(
        &session,
        90,
        30,
        &["Split pane guide"],
        &["Actions", "Split pane action"],
    );
}

#[test]
fn palette_empty_results_frame() {
    let session = palette_fixture(
        vec![crate::palette::PaletteItem::new("new-pane", "New pane")],
        "unmatched query",
    );
    let mut surface = termwiz::surface::Surface::new(90, 30);
    let screen = Rect {
        x: 0,
        y: 0,
        cols: 90,
        rows: 30,
    };
    paint_base(&mut surface, screen);
    session.render(
        &mut surface,
        crate::compositor::Rect {
            x: 0,
            y: 0,
            cols: 90,
            rows: 30,
        },
    );
    let rendered = surface.screen_chars_to_string();
    assert_base_visible(&rendered, "palette empty results", 90);
    assert_at(&rendered, "palette empty results", 8, 11, "unmatched query");
    assert_at(&rendered, "palette empty results", 11, 72, "0 matches");
    assert!(
        !rendered.contains("New pane"),
        "unexpected result row:\n{rendered}"
    );
}

#[test]
fn palette_narrow_width_golden_frame() {
    let session = palette_fixture(
        vec![crate::palette::PaletteItem::new("new-pane", "New pane")],
        "",
    );
    assert_golden(&session, 32, 12, &["New pane"], &[]);
}

#[test]
fn overlay_dismiss_restores_base_frame() {
    use termwiz::input::Modifiers;

    for bytes in [b"\x1b".as_slice(), b"\x1b[27u".as_slice()] {
        let events = termwiz::input::InputParser::new().parse_as_vec(bytes, false);
        let [termwiz::input::InputEvent::Key(key)] = events.as_slice() else {
            panic!("expected one Escape key event, got {events:?}");
        };
        let session = crate::search_everywhere::PaletteSession::new_main(vec![
            crate::palette::PaletteItem::new("new-pane", "New pane"),
        ]);
        assert_restored(
            "palette",
            session,
            key,
            |palette, frame, screen| palette.render(frame, screen),
            |palette, dirty, key| {
                if crate::input::is_escape_key(&key.key) {
                    crate::handlers::overlay::dismiss(palette, dirty)
                } else {
                    false
                }
            },
        );
    }

    let events = termwiz::input::InputParser::new().parse_as_vec(b"\x1b", false);
    let [termwiz::input::InputEvent::Key(key)] = events.as_slice() else {
        panic!("expected one Escape key event, got {events:?}");
    };
    let mut search =
        crate::search_overlay::SearchReplaceOverlay::new("needle", true, false, 10, false);
    search.handle_key(&termwiz::input::KeyCode::Tab, Modifiers::NONE);
    for ch in "swap".chars() {
        search.handle_key(&termwiz::input::KeyCode::Char(ch), Modifiers::NONE);
    }
    let mut search_frame = termwiz::surface::Surface::new(120, 40);
    let screen40 = Rect {
        x: 0,
        y: 0,
        cols: 120,
        rows: 40,
    };
    paint_base(&mut search_frame, screen40);
    search.render(&mut search_frame, screen40);
    let rendered = search_frame.screen_chars_to_string();
    assert_base_visible(&rendered, "search & replace", 120);
    assert_at(&rendered, "search & replace", 11, 14, "search");
    assert_at(&rendered, "search & replace", 11, 22, "needle");
    assert_at(&rendered, "search & replace", 12, 14, "replace");
    assert_at(&rendered, "search & replace", 12, 22, "swap");
    assert_restored(
        "search & replace",
        search,
        key,
        |overlay, frame, screen| overlay.render(frame, screen),
        |overlay, dirty, key| {
            let closes = overlay.as_mut().is_some_and(|overlay| {
                overlay.handle_key(&key.key, Modifiers::NONE)
                    == crate::search_overlay::Outcome::Close
            });
            closes && crate::handlers::overlay::dismiss(overlay, dirty)
        },
    );

    let (registry, errors) =
        crate::help::pages::build_registry(&thegn_core::config::Config::default());
    assert!(errors.is_empty(), "{errors:?}");
    let help =
        crate::help::HelpOverlay::new(std::sync::Arc::new(registry), "index".into(), "F1".into());
    assert_restored(
        "help",
        help,
        key,
        |overlay, frame, screen| overlay.render(frame, screen),
        |overlay, dirty, key| {
            let closes = overlay.as_mut().is_some_and(|overlay| {
                overlay.handle_key(&key.key, Modifiers::NONE) == crate::help::HelpOutcome::Close
            });
            closes && crate::handlers::overlay::dismiss(overlay, dirty)
        },
    );

    let quit =
        crate::handlers::quit_confirm::menu(crate::handlers::quit_confirm::QuitKind::Detach, 2, 1);
    assert_restored(
        "quit confirm",
        quit,
        key,
        |overlay, frame, screen| overlay.render(frame, screen),
        |overlay, dirty, key| {
            let closes = overlay.as_mut().is_some_and(|overlay| {
                overlay.handle_key(&key.key, Modifiers::NONE) == crate::menu::MenuOutcome::Cancel
            });
            closes && crate::handlers::overlay::dismiss(overlay, dirty)
        },
    );
}

#[test]
fn help_overlay_frame() {
    let (registry, errors) =
        crate::help::pages::build_registry(&thegn_core::config::Config::default());
    assert!(errors.is_empty(), "{errors:?}");
    let mut overlay =
        crate::help::HelpOverlay::new(std::sync::Arc::new(registry), "index".into(), "F1".into());
    let mut surface = termwiz::surface::Surface::new(120, 40);
    let screen40 = Rect {
        x: 0,
        y: 0,
        cols: 120,
        rows: 40,
    };
    paint_base(&mut surface, screen40);
    overlay.render(&mut surface, screen40);
    let rendered = surface.screen_chars_to_string();
    assert_base_visible(&rendered, "help", 120);
    assert_at(&rendered, "help", 4, 12, "Welcome");
}

#[test]
fn quit_confirm_frame() {
    let overlay =
        crate::handlers::quit_confirm::menu(crate::handlers::quit_confirm::QuitKind::Detach, 2, 0);
    let mut surface = termwiz::surface::Surface::new(120, 40);
    let screen40 = Rect {
        x: 0,
        y: 0,
        cols: 120,
        rows: 40,
    };
    paint_base(&mut surface, screen40);
    overlay.render(&mut surface, screen40);
    let rendered = surface.screen_chars_to_string();
    assert_base_visible(&rendered, "quit confirm", 120);
    assert_at(&rendered, "quit confirm", 17, 26, "Quit thegn?");
    assert_at(&rendered, "quit confirm", 18, 25, "2 pane(s) keep running");
    assert_at(&rendered, "quit confirm", 19, 31, "confirm");
    assert_at(&rendered, "quit confirm", 20, 31, "cancel");
}

#[test]
fn pre_dispatch_visible_stack_expands_but_running_app_does_not() {
    let mut f = Fixture::new();
    f.app.active = ActiveApp::Tile(0);
    assert!(f.app.active_tile_mut().is_some(), "exercise real takeover");
    assert!(matches!(f.press_bar(), MousePre::Fall(None, _)));
    f.assert_no_activation();
    assert!(!f.down);
    assert!(f.selecting && f.selection.is_some());

    // Same geometry and pane state, now actually displayed by the work tab.
    f.app.active = ActiveApp::Work;
    let MousePre::StackBar(id) = f.press_bar() else {
        panic!("visible collapsed bar must activate");
    };
    assert_eq!(id, 2);
    assert!(f.down);
    assert!(!f.selecting && f.selection.is_none());
    crate::handlers::pane_zoom::activate_stack_member(&mut f.session, &mut f.focus, id);
    assert_eq!(f.session.active_tab().unwrap().focused_pane, 2);
    assert_eq!(f.session.active_tab().unwrap().grow, Grow::Maximized);
    assert_eq!(f.focus.zone, Zone::Center);
}

#[test]
fn pre_dispatch_splash_has_no_clickable_stack_bars() {
    let mut f = Fixture::new();
    // A grown tree has one visible frame even though it has two stack members.
    f.model.load_steps = vec![crate::chrome::LoadStep::active("shell")];
    assert!(matches!(f.press_bar(), MousePre::Fall(None, _)));
    f.assert_no_activation();
    assert!(!f.down);

    f.model.load_steps.clear();
    f.panes.table.clear();
    assert!(matches!(f.press_bar(), MousePre::Fall(None, _)));
    f.assert_no_activation();
    assert!(!f.down);

    f.panes.insert_test_pane(1);
    assert!(matches!(f.press_bar(), MousePre::StackBar(2)));
}

#[test]
fn pre_dispatch_covered_bar_ignores_cursor_claim_and_resets_on_full_frame() {
    let mut f = Fixture::new();
    let bar = f.bar();
    crate::caret::cover(bar);
    crate::caret::claim(bar.x, bar.y);
    assert!(matches!(f.press_bar(), MousePre::Fall(None, _)));
    f.assert_no_activation();
    assert!(!f.down);

    // A full compose retires closed overlays; an unrelated cover must not
    // disable a bar that remains visible (e.g. a toast elsewhere).
    crate::caret::begin_frame();
    crate::caret::cover(f.chrome.masthead);
    assert!(matches!(f.press_bar(), MousePre::StackBar(2)));
}

#[test]
fn pre_dispatch_modal_help_still_consumes_before_stack_dispatch() {
    let mut f = Fixture::new();
    let (reg, errors) = crate::help::pages::build_registry(&thegn_core::config::Config::default());
    assert!(errors.is_empty());
    f.help = Some(crate::help::HelpOverlay::new(
        std::sync::Arc::new(reg),
        "index".into(),
        "F1".into(),
    ));
    assert!(matches!(f.press_bar(), MousePre::Consumed));
    f.assert_no_activation();
    assert!(f.down);
    assert!(!f.selecting && f.selection.is_none());
}

#[test]
fn pre_dispatch_stack_respects_pointer_capture_held_press_and_drawer() {
    let mut f = Fixture::new();
    f.capture = true;
    assert!(matches!(f.press_bar(), MousePre::Fall(None, _)));
    f.assert_no_activation();
    assert!(!f.down);

    f.capture = false;
    f.down = true;
    assert!(matches!(f.press_bar(), MousePre::Fall(None, _)));
    f.assert_no_activation();

    f.down = false;
    f.drawer = Some(99);
    let bar = f.bar();
    f.chrome.drawer = Some(bar);
    assert!(matches!(f.press_bar(), MousePre::Fall(Some((99, r)), _) if r == bar));
    f.assert_no_activation();
    assert!(!f.down);
}

#[test]
fn tab_drag_capture_owns_pane_release_and_ends_before_the_next_click() {
    // A mouse-reporting pane must not consume the release while the tab drag
    // is armed; once the release clears the gesture, its next click is normal.
    assert!(!should_forward_to_pane(true, false, true));
    assert!(should_forward_to_pane(true, false, false));
}

#[test]
fn shift_bypasses_mouse_reporting_pane_for_host_selection() {
    assert!(!should_forward_to_pane(true, true, false));
    assert!(should_forward_to_pane(true, false, false));
}

#[test]
fn forwarded_pane_capture_keeps_drag_and_release_with_the_pressed_pane() {
    let first = crate::compositor::Rect {
        x: 2,
        y: 3,
        cols: 8,
        rows: 5,
    };
    let second = crate::compositor::Rect {
        x: 12,
        y: 3,
        cols: 8,
        rows: 5,
    };
    assert_eq!(
        captured_forwarding_hit(Some((1, first)), true, false, Some((2, second))),
        Some((1, first))
    );
    assert_eq!(
        captured_forwarding_hit(Some((1, first)), true, true, Some((2, second))),
        Some((2, second)),
        "wheel events remain attached to the pane under the pointer"
    );
    let mut capture = Some((1, first));
    assert_eq!(
        captured_forwarding_hit(capture, true, false, Some((2, second))),
        capture,
        "cross-pane drag remains with the press owner"
    );
    assert_eq!(
        captured_forwarding_hit(capture, true, true, Some((2, second))),
        Some((2, second)),
        "wheel is routed under the pointer without retiring capture"
    );
    assert_eq!(
        captured_forwarding_hit(capture, true, false, None),
        capture,
        "release outside a reporting pane still reaches the press owner"
    );
    capture = None;
    assert_eq!(
        captured_forwarding_hit(capture, true, false, Some((2, second))),
        None,
        "a gesture starting on chrome cannot become an orphan drag"
    );
}

#[test]
fn clicking_drawer_pane_focuses_drawer_zone() {
    let mut f = Fixture::new();
    focus_mouse_pane(99, Some(99), &mut f.focus, &mut f.session);
    assert_eq!(f.focus.zone, Zone::Drawer);
    assert_eq!(f.session.active_tab().unwrap().focused_pane, 1);

    focus_mouse_pane(2, Some(99), &mut f.focus, &mut f.session);
    assert_eq!(f.focus.zone, Zone::Center);
    assert_eq!(f.session.active_tab().unwrap().focused_pane, 2);
}

#[test]
fn pre_dispatch_does_not_activate_an_unpaintable_one_column_bar() {
    let mut f = Fixture::new();
    f.chrome.center.cols = 1;
    let center = f.chrome.center;
    let response = f.press_at(center.x, center.y + center.rows - 1);
    assert!(matches!(response, MousePre::Fall(None, _)));
    f.assert_no_activation();
    assert!(!f.down);

    f.chrome.center.cols = 2;
    assert!(matches!(f.press_bar(), MousePre::StackBar(2)));
}

/// Forward a left press at `(x, y)` inside `content` to pane `id`.
fn forward_press(f: &mut Fixture, id: u32, content: Rect) -> bool {
    let m = MouseEvent {
        x: (content.x + 1) as u16,
        y: (content.y + 1) as u16,
        mouse_buttons: MouseButtons::LEFT,
        modifiers: Modifiers::NONE,
    };
    forward_pane_mouse(
        Some((id, content)),
        &m,
        content.x,
        content.y,
        true,
        &mut f.panes,
        &mut f.focus,
        &mut f.session,
        &mut f.down,
        &mut f.selecting,
        &mut f.selection,
        &mut f.dirty,
        false,
        None,
        &mut f.forwarded_capture,
    )
}

/// A mouse-reporting drawer click keeps keyboard focus in the drawer without
/// changing the tab's center pane or its focus history.
#[test]
fn pre_dispatch_drawer_press_keeps_drawer_focus_and_tab_focus_history() {
    let mut f = Fixture::new();
    f.session.active_tab_mut().unwrap().grow = Grow::Tiled;
    f.panes.insert_test_pane(9);
    f.panes.table.get_mut(&9).unwrap().feed(b"\x1b[?1000h");
    let drawer = Rect {
        x: f.chrome.center.x,
        y: f.chrome.center.y + f.chrome.center.rows - 8,
        cols: 100,
        rows: 8,
    };
    f.app = AppHost::new(vec![]);
    f.drawer = Some(9);
    f.chrome.drawer = Some(drawer);
    let history = f.session.active_tab().unwrap().focus_history.clone();

    assert!(matches!(f.press_at(drawer.x, drawer.y), MousePre::Consumed));

    let tab = f.session.active_tab().unwrap();
    assert_eq!(tab.focused_pane, 1, "the center focus stays on a real pane");
    assert!(!tab.focus_history.contains(&9));
    assert_eq!(tab.focus_history, history);
    assert_eq!(f.focus.zone, Zone::Drawer);
}

/// A forwarded press on a mouse-reporting pane inside a real stack expands
/// that member, exactly like a plain content click does.
#[test]
fn forwarded_press_on_a_center_app_focuses_and_activates_it() {
    let mut f = Fixture::new();
    {
        let tab = f.session.active_tab_mut().unwrap();
        tab.grow = Grow::Tiled;
        tab.center = crate::center::CenterTree::Stack {
            panes: vec![1, 2],
            active: 0,
        };
    }
    f.panes.table.get_mut(&2).unwrap().feed(b"\x1b[?1000h");
    let center = f.chrome.center;

    assert!(forward_press(&mut f, 2, center));

    let tab = f.session.active_tab().unwrap();
    assert_eq!(f.focus.zone, Zone::Center);
    assert_eq!(tab.focused_pane, 2);
    assert!(matches!(
        tab.center,
        crate::center::CenterTree::Stack { active: 1, .. }
    ));
}
