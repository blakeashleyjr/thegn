//! The overlays that depend on a clock or on a draft, through the front door:
//! the pipeline board's elapsed-time deadline (which must not exist unless a
//! run is going and the board is open), the calendar's display-zone date and
//! zone-change redraws, the theme builder's live preview, and the search and
//! launch refusals the daemon can send.

use thegn_proto::control_dto::{
    LaunchCatalogEntry, LaunchCatalogReply, SearchApplyFile, SearchQueryReply, SearchReplaceReply,
    SearchResultRow,
};
use thegn_proto::view::{CalendarView, PipelineRowView, PipelineView};

use super::*;
use crate::net::MutationError;
use crate::surfaces::SurfaceHit;
use crate::surfaces::search::Mode;
use crate::surfaces::settings::Change;
use crate::theme::Role;

/// 2027-01-15T08:00:00Z.
const W: u64 = 1_800_000_000_000;
/// 2026-11-19T22:30:00Z (a whole minute).
const NOV19_2230: u64 = 1_795_127_400_000;
/// 2026-11-30T20:00:00Z.
const NOV30_2000: u64 = 1_796_068_800_000;

fn calm(a: &mut App) {
    a.apply_change(Change::ReducedMotion(true), &mut Vec::new());
}

fn publish(
    a: &mut App,
    topic: Topic,
    rev: u64,
    stale: Option<bool>,
    body: ViewBody,
) -> Vec<Effect> {
    a.update(UiEvent::Net(NetEvent::View {
        topic,
        epoch: 1,
        rev,
        stale,
        stale_since_ms: None,
        body,
    }))
}

fn typed(a: &mut App, text: &str) {
    for c in text.chars() {
        key(a, Key::Char(c), Mods::NONE);
    }
}

/// Whether the app's earliest deadline is at most `ms` away.
fn within(a: &App, ms: u64) -> bool {
    a.next_deadline()
        .is_some_and(|due| due <= Instant::now() + Duration::from_millis(ms))
}

// ---- the pipeline board's clock ----------------------------------------------------

fn run(status: &str, age_ms: i64) -> PipelineRowView {
    PipelineRowView {
        status: status.into(),
        dispatched_at_ms: W as i64 - age_ms,
        worktree_path: "/p".into(),
        ..Default::default()
    }
}

fn board(rows: Vec<PipelineRowView>) -> ViewBody {
    ViewBody::Pipeline(PipelineView {
        rows,
        truncated: false,
    })
}

#[test]
fn an_idle_pipeline_board_has_no_deadline_and_a_going_run_has_one_that_ends_with_it() {
    let mut a = app();
    calm(&mut a);
    a.daemon_features.pipeline_v1 = true;
    a.set_fixed_wall_ms(Some(W));
    // A going run with the board shut: nothing is armed.
    publish(
        &mut a,
        Topic::Pipeline,
        1,
        Some(false),
        board(vec![run("running", 5_400)]),
    );
    assert_eq!(a.next_deadline(), None, "closed board, no timer");
    act(&mut a, UiAction::OpenPipelineBoard);
    assert!(within(&a, 1_000), "{:?}", a.next_deadline());
    // Every run finished: idle again.
    publish(
        &mut a,
        Topic::Pipeline,
        2,
        Some(false),
        board(vec![
            run("done", 9_000),
            run("failed", 9_000),
            run("merged", 9_000),
            run("abandoned", 9_000),
        ]),
    );
    assert_eq!(a.next_deadline(), None, "finished runs tick nothing");
    // A run starts: a deadline within the second.
    publish(
        &mut a,
        Topic::Pipeline,
        3,
        Some(false),
        board(vec![run("done", 9_000), run("running", 5_400)]),
    );
    assert!(within(&a, 1_000));
    // The deadline firing redraws and re-arms for the next label change.
    let fired = a.update(UiEvent::Deadline {
        now: Instant::now() + Duration::from_secs(2),
    });
    drop(fired);
    assert!(within(&a, 1_000), "still going: still armed");
    // A stale snapshot's runs may be over: its labels stop counting.
    publish(
        &mut a,
        Topic::Pipeline,
        4,
        Some(true),
        board(vec![run("running", 5_400)]),
    );
    assert_eq!(a.next_deadline(), None);
    publish(
        &mut a,
        Topic::Pipeline,
        5,
        Some(false),
        board(vec![run("running", 5_400)]),
    );
    assert!(within(&a, 1_000));
    // Closing the board removes it.
    key(&mut a, Key::Escape, Mods::NONE);
    assert_eq!(a.next_deadline(), None, "no board, no timer");
}

#[test]
fn a_waiting_run_and_a_queued_run_tick_too_and_an_old_one_ticks_by_the_minute() {
    let mut a = app();
    calm(&mut a);
    a.daemon_features.pipeline_v1 = true;
    a.set_fixed_wall_ms(Some(W));
    publish(
        &mut a,
        Topic::Pipeline,
        1,
        Some(false),
        board(vec![run("waiting_human", 5_400)]),
    );
    act(&mut a, UiAction::OpenPipelineBoard);
    assert!(within(&a, 1_000));
    publish(
        &mut a,
        Topic::Pipeline,
        2,
        Some(false),
        board(vec![run("queued", 5_400)]),
    );
    assert!(within(&a, 1_000));
    // Two hours and 10 s old: the label is `2h 00m`, which changes in 50 s.
    publish(
        &mut a,
        Topic::Pipeline,
        3,
        Some(false),
        board(vec![run("running", 7_210_000)]),
    );
    assert!(
        within(&a, 50_000) && !within(&a, 49_000),
        "{:?}",
        a.next_deadline()
    );
}

// ---- the calendar's zone ---------------------------------------------------------

fn month(year: i32, month: u32, home: i32) -> CalendarView {
    CalendarView {
        year,
        month,
        week_start: "monday".into(),
        home_zone: "Asia/Tokyo".into(),
        home_utc_offset_minutes: home,
        show_agenda: true,
        show_markers: true,
        has_sources: true,
        ..Default::default()
    }
}

fn calendar_app(now: u64) -> App {
    let mut a = app();
    calm(&mut a);
    a.daemon_features.views_v1 = true;
    a.daemon_features.calendar_v1 = true;
    a.set_fixed_wall_ms(Some(now));
    a
}

fn cursor(a: &App) -> (i32, u32, u32, bool) {
    match a.overlay() {
        Some(Overlay::Calendar(s)) => (s.year, s.month, s.selected_day, s.navigated),
        _ => panic!("the calendar is not open"),
    }
}

fn subscribes(fx: &[Effect], year: i32, month: u32) -> bool {
    nets(fx).iter().any(|c| matches!(c, NetCmd::Subscribe(Topic::Calendar { year: y, month: m }) if *y == year && *m == month))
}

fn unsubscribes(fx: &[Effect], year: i32, month: u32) -> bool {
    nets(fx).iter().any(|c| matches!(c, NetCmd::Unsubscribe(Topic::Calendar { year: y, month: m }) if *y == year && *m == month))
}

#[test]
fn the_calendar_opens_on_the_utc_date_then_moves_to_today_in_the_display_zone() {
    let mut a = calendar_app(NOV19_2230);
    act(&mut a, UiAction::OpenCalendar);
    assert_eq!(
        cursor(&a),
        (2026, 11, 19, false),
        "no body yet: UTC is all the client knows"
    );
    // Tokyo is nine hours ahead: it is already the 20th there.
    publish(
        &mut a,
        Topic::Calendar {
            year: 2026,
            month: 11,
        },
        1,
        Some(false),
        ViewBody::Calendar(Box::new(month(2026, 11, 540))),
    );
    assert_eq!(cursor(&a), (2026, 11, 20, false));
    // The same body for a client west of UTC leaves the 19th.
    let mut west = calendar_app(NOV19_2230);
    act(&mut west, UiAction::OpenCalendar);
    publish(
        &mut west,
        Topic::Calendar {
            year: 2026,
            month: 11,
        },
        1,
        Some(false),
        ViewBody::Calendar(Box::new(month(2026, 11, -480))),
    );
    assert_eq!(cursor(&west), (2026, 11, 19, false));
    // A calendar opened after a body was seen starts on the right day at once.
    key(&mut a, Key::Escape, Mods::NONE);
    act(&mut a, UiAction::OpenCalendar);
    assert_eq!(cursor(&a), (2026, 11, 20, false));
}

#[test]
fn a_body_that_puts_today_in_the_next_month_moves_the_overlay_and_its_subscription() {
    let mut a = calendar_app(NOV30_2000);
    let opened = act(&mut a, UiAction::OpenCalendar);
    assert!(subscribes(&opened, 2026, 11));
    assert_eq!(cursor(&a), (2026, 11, 30, false));
    // 20:00Z on the 30th is 05:00 on 1 December in Tokyo.
    let fx = publish(
        &mut a,
        Topic::Calendar {
            year: 2026,
            month: 11,
        },
        1,
        Some(false),
        ViewBody::Calendar(Box::new(month(2026, 11, 540))),
    );
    assert_eq!(cursor(&a), (2026, 12, 1, false));
    assert!(
        unsubscribes(&fx, 2026, 11) && subscribes(&fx, 2026, 12),
        "{fx:?}"
    );
}

#[test]
fn once_the_user_has_moved_a_late_body_does_not_pull_the_cursor_back() {
    let mut a = calendar_app(NOV19_2230);
    act(&mut a, UiAction::OpenCalendar);
    key(&mut a, Key::Char('l'), Mods::NONE);
    assert_eq!(cursor(&a), (2026, 11, 20, true));
    publish(
        &mut a,
        Topic::Calendar {
            year: 2026,
            month: 11,
        },
        1,
        Some(false),
        ViewBody::Calendar(Box::new(month(2026, 11, -480))),
    );
    assert_eq!(
        cursor(&a),
        (2026, 11, 20, true),
        "the body says today is the 19th; the user chose the 20th"
    );
}

#[test]
fn t_returns_to_today_in_the_display_zone_and_follows_its_month() {
    let mut a = calendar_app(NOV30_2000);
    act(&mut a, UiAction::OpenCalendar);
    publish(
        &mut a,
        Topic::Calendar {
            year: 2026,
            month: 11,
        },
        1,
        Some(false),
        ViewBody::Calendar(Box::new(month(2026, 11, 540))),
    );
    publish(
        &mut a,
        Topic::Calendar {
            year: 2026,
            month: 12,
        },
        1,
        Some(false),
        ViewBody::Calendar(Box::new(month(2026, 12, 540))),
    );
    assert_eq!(cursor(&a).2, 1);
    key(&mut a, Key::Char('['), Mods::NONE);
    assert_eq!((cursor(&a).1, cursor(&a).3), (11, true));
    let fx = key(&mut a, Key::Char('t'), Mods::NONE);
    assert_eq!(cursor(&a), (2026, 12, 1, true));
    assert!(unsubscribes(&fx, 2026, 11) && subscribes(&fx, 2026, 12));
}

#[test]
fn a_click_on_a_neighbouring_months_day_selects_it_and_follows_its_month() {
    let mut a = calendar_app(NOV19_2230);
    act(&mut a, UiAction::OpenCalendar);
    publish(
        &mut a,
        Topic::Calendar {
            year: 2026,
            month: 11,
        },
        1,
        Some(false),
        ViewBody::Calendar(Box::new(month(2026, 11, 540))),
    );
    // November 2026 starts on a Sunday: with Monday weeks the first cell is 26 October.
    let mut fx = Vec::new();
    a.surface_click(SurfaceHit::Row(0), &mut fx);
    assert_eq!(cursor(&a), (2026, 10, 26, true));
    assert!(
        unsubscribes(&fx, 2026, 11) && subscribes(&fx, 2026, 10),
        "{fx:?}"
    );
}

#[test]
fn the_calendar_redraw_deadline_is_the_next_minute_or_the_zone_change_and_only_while_open() {
    let mut a = calendar_app(NOV19_2230);
    assert_eq!(a.next_deadline(), None);
    act(&mut a, UiAction::OpenCalendar);
    // No body yet: the next minute change of a clock.
    assert_eq!(a.calendar_wait(), Duration::from_secs(60));
    let mut view = month(2026, 11, 540);
    view.home_next_transition_at_ms = Some(NOV19_2230 as i64 + 30_000);
    view.home_offset_after_minutes = Some(600);
    publish(
        &mut a,
        Topic::Calendar {
            year: 2026,
            month: 11,
        },
        1,
        Some(false),
        ViewBody::Calendar(Box::new(view)),
    );
    assert_eq!(
        a.calendar_wait(),
        Duration::from_secs(30),
        "the zone change falls inside the minute"
    );
    assert!(within(&a, 30_000) && !within(&a, 29_000));
    key(&mut a, Key::Escape, Mods::NONE);
    assert_eq!(a.next_deadline(), None, "closed: no calendar timer");
}

// ---- the theme builder -------------------------------------------------------------

fn builder_open(a: &App) -> bool {
    matches!(a.overlay(), Some(Overlay::ThemeBuilder(_)))
}

#[test]
fn the_builder_shows_the_draft_on_the_whole_app_and_escape_puts_the_old_theme_back() {
    let mut a = app();
    calm(&mut a);
    let before = a.theme.clone();
    act(&mut a, UiAction::ThemeBuilderOpen);
    assert_eq!(kind(&a), Some(Kind::ThemeBuilder));
    typed(&mut a, "#102030");
    assert_eq!(
        a.theme.bg0,
        thegn_gfx::Rgba::rgb8(0x10, 0x20, 0x30),
        "the app is drawn in the draft"
    );
    assert_eq!(a.theme.term_bg, a.theme.bg0, "so are the panes");
    assert_ne!(a.theme, before);
    key(&mut a, Key::Escape, Mods::NONE);
    assert!(a.overlay().is_none());
    assert_eq!(a.theme, before, "nothing was saved: the old theme is back");
    assert!(a.surfaces.prefs.themes.is_empty());
}

#[test]
fn a_half_typed_colour_leaves_the_theme_alone_and_says_why() {
    let mut a = app();
    calm(&mut a);
    let before = a.theme.clone();
    act(&mut a, UiAction::ThemeBuilderOpen);
    typed(&mut a, "#12");
    assert_eq!(a.theme, before);
    let Some(Overlay::ThemeBuilder(b)) = a.overlay() else {
        panic!("open")
    };
    assert!(
        b.notice
            .as_ref()
            .is_some_and(|n| n.problem && n.text.contains("hex digits")),
        "{:?}",
        b.notice
    );
    assert!(!b.hex_valid());
}

#[test]
fn the_arrows_move_between_roles_and_the_nudge_keys_change_the_selected_one() {
    let mut a = app();
    calm(&mut a);
    act(&mut a, UiAction::ThemeBuilderOpen);
    let before = a.theme.clone();
    key(&mut a, Key::Down, Mods::NONE);
    {
        let Some(Overlay::ThemeBuilder(b)) = a.overlay() else {
            panic!("open")
        };
        assert_eq!(b.role(), Role::Bg1);
    }
    key(&mut a, Key::Up, Mods::ALT);
    assert!(
        a.theme.bg1 != before.bg1,
        "Alt+Up lightens the selected role"
    );
    key(&mut a, Key::Up, Mods::ALT | Mods::SHIFT);
    key(&mut a, Key::Down, Mods::ALT | Mods::SHIFT);
    key(&mut a, Key::Down, Mods::ALT);
    assert_eq!(a.theme.bg1, before.bg1, "darker undoes lighter");
    // Alt+Right steps the base preset: everything starts over from it.
    key(&mut a, Key::Right, Mods::ALT);
    assert_ne!(
        a.theme.name, "",
        "the draft keeps the name of what was in force"
    );
    assert_ne!(
        a.theme.bg0, before.bg0,
        "a different base is a different background"
    );
}

#[test]
fn saving_names_the_theme_persists_it_selects_it_and_keeps_it_on_close() {
    let mut a = app();
    calm(&mut a);
    act(&mut a, UiAction::ThemeBuilderOpen);
    typed(&mut a, "#102030");
    key(&mut a, Key::Tab, Mods::NONE);
    typed(&mut a, "dusk");
    let fx = key(&mut a, Key::Enter, Mods::NONE);
    let saved = persisted(&fx)
        .last()
        .map(|c| (c.theme.clone(), c.themes.clone()))
        .expect("the config was written");
    assert_eq!(saved.0.as_deref(), Some("dusk"), "saving selects it");
    assert_eq!(saved.1.len(), 1);
    assert_eq!(saved.1[0].name, "dusk");
    assert!(
        saved.1[0]
            .colors
            .contains(&(Role::Bg0, thegn_gfx::Rgba::rgb8(0x10, 0x20, 0x30)))
    );
    assert_eq!(
        saved.1[0].colors.len(),
        Role::ALL.len(),
        "every role is stored"
    );
    assert_eq!(a.theme.name, "dusk");
    // The builder stays open, says so, and closing keeps the saved theme.
    assert!(builder_open(&a));
    key(&mut a, Key::Escape, Mods::NONE);
    assert_eq!(
        (a.theme.name.as_str(), a.theme.bg0),
        ("dusk", thegn_gfx::Rgba::rgb8(0x10, 0x20, 0x30))
    );
    // Settings offers it beside the presets.
    act(&mut a, UiAction::OpenSettings);
    let Some(Overlay::Settings(s)) = a.overlay() else {
        panic!("settings")
    };
    assert!(
        s.themes.iter().any(|t| t.name == "dusk" && t.custom),
        "{:?}",
        s.themes.iter().map(|t| &t.name).collect::<Vec<_>>()
    );
    assert_eq!(
        s.selected_theme(),
        Some("dusk"),
        "the cursor starts on the theme in use"
    );
}

#[test]
fn a_saved_theme_is_chosen_and_cycled_like_a_preset() {
    let mut a = app();
    calm(&mut a);
    act(&mut a, UiAction::ThemeBuilderOpen);
    typed(&mut a, "#102030");
    key(&mut a, Key::Char('s'), Mods::CTRL);
    // Saving without a name was refused and moved the keyboard to the name field.
    typed(&mut a, "dusk");
    key(&mut a, Key::Char('s'), Mods::CTRL);
    key(&mut a, Key::Escape, Mods::NONE);
    act(&mut a, UiAction::SetTheme("nord".into()));
    assert_eq!(a.theme.name, "nord");
    act(&mut a, UiAction::SetTheme("dusk".into()));
    assert_eq!(
        (a.theme.name.as_str(), a.theme.bg0),
        ("dusk", thegn_gfx::Rgba::rgb8(0x10, 0x20, 0x30))
    );
    assert!(a.theme_names().contains(&"dusk".to_string()));
    assert_eq!(
        a.theme_names().last().map(String::as_str),
        Some("dusk"),
        "custom themes follow the presets"
    );
}

#[test]
fn saving_without_a_usable_name_is_refused_and_the_name_field_takes_the_keyboard() {
    let mut a = app();
    calm(&mut a);
    let before = a.theme.clone();
    act(&mut a, UiAction::ThemeBuilderOpen);
    typed(&mut a, "#102030");
    let fx = key(&mut a, Key::Char('s'), Mods::CTRL);
    assert!(persisted(&fx).is_empty(), "nothing was written");
    {
        let Some(Overlay::ThemeBuilder(b)) = a.overlay() else {
            panic!("open")
        };
        assert_eq!(b.focus, crate::surfaces::theme_builder::Field::Name);
        assert!(b.notice.as_ref().is_some_and(|n| n.problem));
    }
    // A built-in name is refused too.
    typed(&mut a, "nord");
    let fx = key(&mut a, Key::Enter, Mods::NONE);
    assert!(persisted(&fx).is_empty());
    key(&mut a, Key::Escape, Mods::NONE);
    assert_eq!(a.theme, before);
}

#[test]
fn opening_the_builder_on_a_saved_theme_edits_it_in_place() {
    let mut a = app();
    calm(&mut a);
    act(&mut a, UiAction::ThemeBuilderOpen);
    typed(&mut a, "#102030");
    key(&mut a, Key::Tab, Mods::NONE);
    typed(&mut a, "dusk");
    key(&mut a, Key::Enter, Mods::NONE);
    key(&mut a, Key::Escape, Mods::NONE);
    act(&mut a, UiAction::ThemeBuilderOpen);
    {
        let Some(Overlay::ThemeBuilder(b)) = a.overlay() else {
            panic!("open")
        };
        assert_eq!(
            b.save_name(),
            "dusk",
            "the name field starts with the theme's own"
        );
        assert_eq!(b.draft.bg0, thegn_gfx::Rgba::rgb8(0x10, 0x20, 0x30));
        assert!(!b.dirty());
    }
    typed(&mut a, "#405060");
    let fx = key(&mut a, Key::Char('s'), Mods::CTRL);
    let themes = persisted(&fx)
        .last()
        .map(|c| c.themes.clone())
        .expect("saved");
    assert_eq!(themes.len(), 1, "saved over, not beside");
    assert!(
        themes[0]
            .colors
            .contains(&(Role::Bg0, thegn_gfx::Rgba::rgb8(0x40, 0x50, 0x60)))
    );
}

#[test]
fn the_chord_opens_and_closes_the_builder_and_closing_restores_the_theme() {
    let mut a = app();
    calm(&mut a);
    let before = a.theme.clone();
    key(&mut a, Key::Char('t'), Mods::CTRL | Mods::ALT | Mods::SHIFT);
    assert!(builder_open(&a), "Ctrl+Alt+Shift+T opens it");
    typed(&mut a, "#102030");
    key(&mut a, Key::Char('t'), Mods::CTRL | Mods::ALT | Mods::SHIFT);
    assert!(a.overlay().is_none(), "the same chord closes it");
    assert_eq!(a.theme, before);
    // Opening another overlay over it also puts the theme back.
    act(&mut a, UiAction::ThemeBuilderOpen);
    typed(&mut a, "#102030");
    act(&mut a, UiAction::OpenHelp);
    assert_eq!(a.theme, before);
}

#[test]
fn high_contrast_is_previewed_over_the_draft_but_never_written_into_the_saved_theme() {
    let mut a = app();
    calm(&mut a);
    a.apply_change(Change::HighContrast(true), &mut Vec::new());
    let base = Theme::preset("prism").unwrap();
    let base_text = base.text;
    assert_ne!(a.theme, base, "high contrast changed the theme");
    act(&mut a, UiAction::ThemeBuilderOpen);
    key(&mut a, Key::Tab, Mods::NONE);
    typed(&mut a, "plain");
    let fx = key(&mut a, Key::Enter, Mods::NONE);
    let themes = persisted(&fx)
        .last()
        .map(|c| c.themes.clone())
        .expect("saved");
    let stored = themes[0]
        .colors
        .iter()
        .find(|(r, _)| *r == Role::Text)
        .map(|(_, c)| *c);
    assert_eq!(
        stored,
        Some(base_text),
        "the stored colour is the palette's, not the derived one"
    );
    let saved = Theme::custom(&themes[0]).unwrap();
    assert_ne!(a.theme, saved, "and the app is still in high contrast");
}

// ---- search ----------------------------------------------------------------------

fn search_app() -> App {
    let mut a = app();
    calm(&mut a);
    a.daemon_features.search_v1 = true;
    a
}

fn search_state(a: &App) -> &crate::surfaces::search::SearchState {
    match a.overlay() {
        Some(Overlay::Search(s)) => s,
        _ => panic!("search is not open"),
    }
}

fn row(path: &str, line: usize) -> SearchResultRow {
    SearchResultRow {
        path: path.into(),
        line,
        column: 1,
        preview: "main".into(),
        replacement: Some("start".into()),
        worktree: "/w".into(),
    }
}

fn refused(code: &str, message: &str) -> MutationError {
    MutationError {
        code: Some(code.into()),
        message: message.into(),
    }
}

fn requested_replace(fx: &[Effect]) -> Vec<(bool, u64)> {
    nets(fx)
        .into_iter()
        .filter_map(|c| match c {
            NetCmd::SearchReplace { body, generation } => {
                Some((body.plan_id.is_some(), *generation))
            }
            _ => None,
        })
        .collect()
}

/// A preview confirmed up to the Apply button: returns the apply request's generation.
fn replace_to_apply(a: &mut App) -> u64 {
    act(a, UiAction::SearchReplaceOpen);
    typed(a, "main");
    key(a, Key::Tab, Mods::NONE);
    typed(a, "start");
    let fx = key(a, Key::Enter, Mods::NONE);
    let generation = requested_replace(&fx)
        .first()
        .expect("a preview is requested")
        .1;
    a.update(UiEvent::Net(NetEvent::SearchReplaceResult {
        generation,
        result: Ok(SearchReplaceReply {
            plan_id: "plan".into(),
            replacements: vec![row("a.rs", 1), row("b.rs", 2)],
            applied: 0,
            files: vec![],
        }),
    }));
    key(a, Key::Enter, Mods::NONE);
    key(a, Key::Right, Mods::NONE);
    let fx = key(a, Key::Enter, Mods::NONE);
    requested_replace(&fx)
        .first()
        .expect("the apply is requested")
        .1
}

#[test]
fn a_glob_the_daemon_would_refuse_is_stopped_in_its_field_before_any_request() {
    let mut a = search_app();
    act(&mut a, UiAction::SearchFiles);
    typed(&mut a, "main");
    key(&mut a, Key::Tab, Mods::NONE);
    typed(&mut a, "/etc/*");
    let problem = search_state(&a)
        .problem()
        .expect("an absolute glob is refused");
    assert_eq!(problem.field, crate::surfaces::search_rules::INCLUDE);
    let fx = key(&mut a, Key::Enter, Mods::NONE);
    assert!(
        !nets(&fx)
            .iter()
            .any(|c| matches!(c, NetCmd::SearchQuery { .. })),
        "no request is made"
    );
    assert!(
        search_state(&a)
            .message
            .as_deref()
            .is_some_and(|m| m.contains("relative")),
        "{:?}",
        search_state(&a).message
    );
    // Fixing the glob makes the same Enter go through.
    for _ in 0..6 {
        key(&mut a, Key::Backspace, Mods::NONE);
    }
    typed(&mut a, "src/*.rs");
    assert!(search_state(&a).problem().is_none());
    let fx = key(&mut a, Key::Enter, Mods::NONE);
    assert!(nets(&fx).iter().any(
        |c| matches!(c, NetCmd::SearchQuery { body, .. } if body.include_globs == ["src/*.rs"])
    ));
}

#[test]
fn an_oversized_query_is_stopped_with_its_byte_count() {
    let mut a = search_app();
    act(&mut a, UiAction::SearchFiles);
    a.update(UiEvent::Ime(
        "x".repeat(crate::surfaces::search_rules::MAX_QUERY_BYTES + 1),
    ));
    let problem = search_state(&a).problem().expect("too long");
    assert!(
        problem.text.contains("4097") && problem.text.contains("4096"),
        "{}",
        problem.text
    );
    let fx = key(&mut a, Key::Enter, Mods::NONE);
    assert!(
        !nets(&fx)
            .iter()
            .any(|c| matches!(c, NetCmd::SearchQuery { .. }))
    );
}

#[test]
fn a_busy_daemon_and_a_too_large_search_are_reported_in_words() {
    let mut a = search_app();
    act(&mut a, UiAction::SearchFiles);
    typed(&mut a, "main");
    let fx = key(&mut a, Key::Enter, Mods::NONE);
    let generation = nets(&fx)
        .into_iter()
        .find_map(|c| match c {
            NetCmd::SearchQuery { generation, .. } => Some(*generation),
            _ => None,
        })
        .expect("asked");
    a.update(UiEvent::Net(NetEvent::SearchQueryResult {
        generation,
        result: Err(refused("unavailable", "2 searches are already running")),
    }));
    assert!(
        search_state(&a)
            .message
            .as_deref()
            .is_some_and(|m| m.contains("Another search is running"))
    );
    let fx = key(&mut a, Key::Enter, Mods::NONE);
    let generation = nets(&fx)
        .into_iter()
        .find_map(|c| match c {
            NetCmd::SearchQuery { generation, .. } => Some(*generation),
            _ => None,
        })
        .expect("asked again");
    a.update(UiEvent::Net(NetEvent::SearchQueryResult {
        generation,
        result: Err(refused("bad_request", "bad regex: unclosed group")),
    }));
    assert!(
        search_state(&a)
            .message
            .as_deref()
            .is_some_and(|m| m.contains("unclosed group"))
    );
    a.update(UiEvent::Net(NetEvent::SearchQueryResult {
        generation,
        result: Err(refused("no_scope", "missing required scope: read")),
    }));
    assert!(
        search_state(&a)
            .message
            .as_deref()
            .is_some_and(|m| m.contains("read scope"))
    );
}

#[test]
fn an_apply_that_the_daemon_refuses_as_stale_writes_nothing_and_asks_for_a_new_preview() {
    let mut a = search_app();
    let generation = replace_to_apply(&mut a);
    let fx = a.update(UiEvent::Net(NetEvent::SearchReplaceResult {
        generation,
        result: Err(refused(
            "failed_precondition",
            "plan does not match the files",
        )),
    }));
    assert!(
        requested_replace(&fx).is_empty(),
        "no automatic retry: the user decides"
    );
    let state = search_state(&a);
    assert_eq!(state.mode, Mode::Replace);
    assert!(state.preview.is_none(), "the dead plan is dropped");
    assert!(
        state
            .message
            .as_deref()
            .is_some_and(|m| m.contains("nothing was written") && m.contains("Preview again")),
        "{:?}",
        state.message
    );
    // Enter asks for a fresh preview, without a plan id.
    let fx = key(&mut a, Key::Enter, Mods::NONE);
    assert_eq!(
        requested_replace(&fx)
            .iter()
            .map(|r| r.0)
            .collect::<Vec<_>>(),
        [false]
    );
}

#[test]
fn a_preview_the_daemon_refuses_does_not_loop_and_says_why() {
    let mut a = search_app();
    act(&mut a, UiAction::SearchReplaceOpen);
    typed(&mut a, "main");
    key(&mut a, Key::Tab, Mods::NONE);
    typed(&mut a, "start");
    let fx = key(&mut a, Key::Enter, Mods::NONE);
    let generation = requested_replace(&fx).first().expect("preview").1;
    let fx = a.update(UiEvent::Net(NetEvent::SearchReplaceResult {
        generation,
        result: Err(refused("failed_precondition", "src/a.rs is a symlink")),
    }));
    assert!(
        requested_replace(&fx).is_empty(),
        "a refused preview is not asked again"
    );
    assert!(
        search_state(&a)
            .message
            .as_deref()
            .is_some_and(|m| m.contains("symlink"))
    );
    let fx = a.update(UiEvent::Net(NetEvent::SearchReplaceResult {
        generation,
        result: Err(refused("resource_exhausted", "plan exceeds 1000 matches")),
    }));
    assert!(requested_replace(&fx).is_empty());
    assert!(
        search_state(&a)
            .message
            .as_deref()
            .is_some_and(|m| m.contains("plan exceeds 1000 matches") && m.contains("narrow"))
    );
}

#[test]
fn an_applied_replacement_lists_each_file_and_counts_the_ones_that_failed() {
    let mut a = search_app();
    let generation = replace_to_apply(&mut a);
    a.update(UiEvent::Net(NetEvent::SearchReplaceResult {
        generation,
        result: Ok(SearchReplaceReply {
            plan_id: "plan".into(),
            replacements: vec![],
            applied: 1,
            files: vec![
                SearchApplyFile {
                    path: "a.rs".into(),
                    applied: 1,
                    error: None,
                },
                SearchApplyFile {
                    path: "b.rs".into(),
                    applied: 0,
                    error: Some("the final rename failed".into()),
                },
            ],
        }),
    }));
    let state = search_state(&a);
    assert_eq!(state.mode, Mode::Applied);
    let outcome = state.outcome.as_ref().expect("the outcome is kept");
    assert_eq!(
        (outcome.applied, outcome.files.len(), outcome.failed()),
        (1, 2, 1)
    );
    assert_eq!(
        state.message.as_deref(),
        Some("Applied 1 replacement; 1 of 2 files could not be written")
    );
    assert!(
        state.preview.is_none() && state.results.is_empty(),
        "the old answers describe files that changed"
    );
    // Enter starts the next replacement; a stray reply of the old generation changes nothing.
    key(&mut a, Key::Enter, Mods::NONE);
    assert_eq!(search_state(&a).mode, Mode::Replace);
    assert!(search_state(&a).outcome.is_none());
}

#[test]
fn page_keys_never_run_past_the_end_of_the_results() {
    let mut a = search_app();
    act(&mut a, UiAction::SearchFiles);
    typed(&mut a, "main");
    let fx = key(&mut a, Key::Enter, Mods::NONE);
    let generation = nets(&fx)
        .into_iter()
        .find_map(|c| match c {
            NetCmd::SearchQuery { generation, .. } => Some(*generation),
            _ => None,
        })
        .expect("asked");
    a.update(UiEvent::Net(NetEvent::SearchQueryResult {
        generation,
        result: Ok(SearchQueryReply {
            results: vec![row("a.rs", 1), row("a.rs", 2), row("b.rs", 3)],
            offset: 0,
            truncated: false,
        }),
    }));
    key(&mut a, Key::PageDown, Mods::NONE);
    assert_eq!(search_state(&a).selected, 2);
    key(&mut a, Key::PageUp, Mods::NONE);
    assert_eq!(search_state(&a).selected, 0);
}

// ---- launch ----------------------------------------------------------------------

fn launch_open_with_one_entry(a: &mut App, entry: LaunchCatalogEntry) -> u64 {
    a.update(UiEvent::Net(NetEvent::LaunchFeature(true)));
    let fx = act(a, UiAction::LaunchMenu);
    let generation = nets(&fx)
        .into_iter()
        .find_map(|c| match c {
            NetCmd::LaunchCatalog { generation } => Some(*generation),
            _ => None,
        })
        .expect("catalog asked");
    a.update(UiEvent::Net(NetEvent::LaunchCatalogResult {
        generation,
        result: Ok(LaunchCatalogReply {
            entries: vec![entry],
        }),
    }));
    let fx = key(a, Key::Enter, Mods::NONE);
    nets(&fx)
        .into_iter()
        .find_map(|c| match c {
            NetCmd::LaunchOpen { generation, .. } => Some(*generation),
            _ => None,
        })
        .expect("launch asked")
}

fn entry(id: &str) -> LaunchCatalogEntry {
    LaunchCatalogEntry {
        id: id.into(),
        label: "Review".into(),
        kind: "preset".into(),
        description: "two panes".into(),
        launchable: true,
    }
}

#[test]
fn an_unknown_launch_id_reloads_the_catalog_and_a_refused_config_keeps_the_picker_open() {
    let mut a = app();
    calm(&mut a);
    let generation = launch_open_with_one_entry(&mut a, entry("preset:review"));
    let fx = a.update(UiEvent::Net(NetEvent::LaunchOpenResult {
        generation,
        result: Err(refused("not_found", "unknown launch id")),
    }));
    assert!(
        nets(&fx)
            .iter()
            .any(|c| matches!(c, NetCmd::LaunchCatalog { .. })),
        "the list is fetched again"
    );
    match a.overlay() {
        Some(Overlay::Launch(s)) => {
            assert!(
                s.error
                    .as_deref()
                    .is_some_and(|e| e.contains("no longer in the daemon's launch catalog")),
                "{:?}",
                s.error
            );
            assert!(s.loading);
        }
        _ => panic!("the picker stays open"),
    }
    // A refused preset (the daemon's config does not allow it) says so and does not reload.
    let mut b = app();
    calm(&mut b);
    let generation = launch_open_with_one_entry(&mut b, entry("preset:review"));
    let fx = b.update(UiEvent::Net(NetEvent::LaunchOpenResult {
        generation,
        result: Err(refused("failed_precondition", "preset has no commands")),
    }));
    assert!(
        !nets(&fx)
            .iter()
            .any(|c| matches!(c, NetCmd::LaunchCatalog { .. }))
    );
    assert!(
        matches!(b.overlay(), Some(Overlay::Launch(s)) if s.error.as_deref().is_some_and(|e| e.contains("preset has no commands")))
    );
}

#[test]
fn a_stale_launch_reply_is_ignored_after_the_picker_moved_on() {
    let mut a = app();
    calm(&mut a);
    let generation = launch_open_with_one_entry(&mut a, entry("preset:review"));
    a.update(UiEvent::Net(NetEvent::LaunchOpenResult {
        generation: generation.wrapping_sub(1),
        result: Err(refused("no_scope", "x")),
    }));
    assert!(
        matches!(a.overlay(), Some(Overlay::Launch(s)) if s.error.is_none()),
        "an old answer changes nothing"
    );
}
