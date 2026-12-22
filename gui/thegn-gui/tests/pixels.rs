//! Pixel goldens of the whole app, drawn by the software renderer
//! (`thegn-gfx`'s `cpu` feature): the first images of the GUI that anyone can
//! look at without a GPU.
//!
//! The demo-mode app (built-in fake worktrees and sessions, scripted output)
//! is driven into a state through its public event surface, painted by the
//! real `View` into a real `Scene`, and rasterised by `CpuRenderer`. Nothing
//! reads a clock or the host's fonts: the demo scripts are stepped, not slept,
//! and the text system has only the bundled faces.
//!
//! - Goldens: `tests/golden/<state>_<w>x<h>@<scale>.png`.
//! - Re-record after an intended change: `THEGN_GUI_UPDATE_GOLDEN=1 cargo test
//!   -p thegn-gui --test pixels`, then LOOK at the images.
//! - Every run copies the rendered frames to `<repo>/target/gui-shots/`.
//! - A mismatch writes `<name>.actual.png` and `<name>.diff.png` beside the
//!   golden (red = changed) and prints the paths.
//!
//! The comparison tolerates ±3 per channel on a few dozen pixels (a libm
//! last-ulp difference on another machine); anything bigger fails.

mod common;

use common::{Rig, check_png, scenes};
use thegn_gui::actions::UiAction;

/// Window (physical px) and scale: a desktop, a HiDPI laptop, and the browser
/// test's awkward fractional scale.
const SIZES: [(u32, u32, f32); 3] = [(1280, 800, 1.0), (1600, 1000, 2.0), (955, 654, 2.65)];

fn tag(w: u32, h: u32, s: f32) -> String {
    format!("{w}x{h}@{s:.2}")
}

/// Render `build`'s state at every size and compare with its golden.
fn golden(state: &str, build: impl Fn(&mut Rig)) {
    for (w, h, s) in SIZES {
        let mut r = Rig::new(w, h, s);
        build(&mut r);
        r.settle(80);
        let frame = r.cpu();
        assert_eq!((frame.width, frame.height), (w, h));
        check_png("golden", &format!("{state}_{}", tag(w, h, s)), &frame);
    }
}

/// [`golden`] at one more window: 1273x871, the browser size where the
/// account picker's rows were first seen overlapping.
const BROWSER: (u32, u32, f32) = (1273, 871, 1.0);

fn golden_browser(state: &str, build: impl Fn(&mut Rig)) {
    let (w, h, s) = BROWSER;
    let mut r = Rig::new(w, h, s);
    build(&mut r);
    r.settle(80);
    check_png("golden", &format!("{state}_{}", tag(w, h, s)), &r.cpu());
}

/// The account picker, the bundle picker and the identity picker at the
/// browser's size: two-line rows, every one with its caption under it.
#[test]
fn the_pickers_at_the_browser_size() {
    golden_browser("bindings_picker", common::surface_scenes::bindings_picker);
    golden_browser("usage", common::surface_scenes::usage_open);
    golden_browser("monitor", common::surface_scenes::monitor_open);
    golden_browser("pipeline", common::surface_scenes::pipeline_open);
    golden_browser("shares", common::surface_scenes::shares_open);
    golden_browser("calendar", common::surface_scenes::calendar_open);
    golden_browser("theme_builder", common::surface_scenes::theme_builder);
}

macro_rules! state {
    ($(#[$m:meta])* $test:ident, $name:literal, $build:path) => {
        $(#[$m])*
        #[test]
        fn $test() {
            golden($name, $build);
        }
    };
}

state!(empty_state, "empty", scenes::empty);
state!(one_pane_attached, "one_pane", scenes::one_pane);
state!(
    synchronized_panes,
    "sync_panes",
    common::surface_scenes::sync_panes
);
state!(
    touch_accessory_row,
    "touch_accessory_row",
    scenes::touch_accessory_row
);
state!(
    one_pane_high_contrast,
    "one_pane_high_contrast",
    scenes::one_pane_high_contrast
);
state!(three_pane_split, "three_panes", scenes::three_panes);
state!(palette_open_with_a_filter, "palette", scenes::palette);
state!(
    palette_detach_action,
    "palette_detach",
    scenes::palette_detach
);
state!(sidebar_hidden, "sidebar_hidden", scenes::sidebar_hidden);
state!(panel_hidden, "panel_hidden", scenes::panel_hidden);
state!(
    observer_pane_fitted_to_its_pane,
    "observer_fit",
    scenes::observer_fit
);
state!(scrolled_back_pane, "scrolled", scenes::scrolled);
state!(selected_text, "selection", scenes::selection);
state!(search_overlay_with_matches, "search", scenes::search_open);
state!(link_under_the_pointer, "link_hover", scenes::link_hover);
state!(
    wide_emoji_and_underline_styles,
    "text_styles",
    scenes::text_styles
);
state!(
    panel_errors_not_configured_none_unavailable,
    "panel_errors",
    scenes::panel_errors_state
);
state!(
    pairing_confirmation_modal,
    "pair_confirm",
    scenes::pair_confirm
);
state!(
    connection_lost_banner_and_reconnecting_pane,
    "disconnected",
    scenes::disconnected
);

state!(help_overlay, "help", common::surface_scenes::help_open);
state!(
    help_search_results,
    "help_search",
    common::surface_scenes::help_search
);
state!(
    help_keybindings_page,
    "help_keys",
    common::surface_scenes::help_keys
);
state!(
    settings_theme_picker,
    "settings_themes",
    common::surface_scenes::settings_themes
);
state!(
    settings_display_tab,
    "settings_display",
    common::surface_scenes::settings_display
);
state!(
    settings_terminal_tab,
    "settings_terminal",
    common::surface_scenes::settings_terminal
);
state!(
    settings_keyboard_tab_with_app_keys_chip,
    "settings_keyboard",
    common::surface_scenes::settings_keyboard
);
state!(
    keymap_viewer_with_a_filter,
    "keymap",
    common::surface_scenes::keymap_open
);
state!(
    notification_inbox,
    "inbox",
    common::surface_scenes::inbox_open
);
state!(
    daemon_notification_inbox,
    "inbox_daemon",
    common::surface_scenes::inbox_daemon
);
state!(
    notification_inbox_refused,
    "inbox_notifications_refused",
    common::surface_scenes::inbox_notifications_refused
);
state!(
    git_diff_overlay,
    "git_diff",
    common::surface_scenes::diff_open
);
state!(
    git_diff_index_range,
    "diff_git_index",
    common::surface_scenes::diff_git_index
);
state!(
    git_diff_staged_view,
    "diff_staged_view",
    common::surface_scenes::diff_staged_view
);
state!(
    git_diff_discard_confirmation,
    "diff_discard_confirm",
    common::surface_scenes::diff_discard_confirm
);
state!(
    git_diff_discard_report,
    "diff_discard_report",
    common::surface_scenes::diff_discard_report
);
state!(
    git_diff_stage_in_flight,
    "diff_stage_in_flight",
    common::surface_scenes::diff_stage_in_flight
);
state!(
    git_diff_side_by_side_overlay,
    "git_diff_side_by_side",
    common::surface_scenes::diff_side_by_side_open
);
state!(
    git_diff_with_the_commit_editor_focused,
    "diff_commit_editor_focused",
    common::surface_scenes::diff_commit_editor_focused
);
state!(
    git_diff_with_the_file_list_focused,
    "diff_list_focused",
    common::surface_scenes::diff_list_focused
);
state!(
    git_diff_over_stale_git_data,
    "diff_stale",
    common::surface_scenes::diff_stale
);
state!(
    push_asks_before_it_goes,
    "git_sync_confirmation",
    common::surface_scenes::git_sync_confirmation
);
state!(
    stale_panel_and_sidebar_are_dimmed_and_dated,
    "stale_panel",
    common::surface_scenes::stale_panel
);
state!(
    a_lost_git_reply_is_an_unknown_outcome_being_checked,
    "git_outcome_unknown",
    common::surface_scenes::git_outcome_unknown
);
state!(
    an_unreadable_panel_keeps_the_last_good_copy_and_says_why,
    "panel_unreadable",
    common::surface_scenes::panel_unreadable
);
state!(
    an_unreadable_panel_with_nothing_held_is_not_a_spinner,
    "panel_unreadable_empty",
    common::surface_scenes::panel_unreadable_empty
);
state!(
    an_unreadable_overlay_topic_says_so,
    "pipeline_unreadable",
    common::surface_scenes::pipeline_unreadable
);
state!(
    palette_ranks_the_pull_request_surface_for_pull_req,
    "palette_pull_request_ranked",
    common::surface_scenes::palette_pull_request_ranked
);
state!(
    pull_request_overlay,
    "pull_request",
    common::surface_scenes::pr_open
);
state!(
    checks_with_log_viewer,
    "checks_logs",
    common::surface_scenes::checks_open
);
state!(
    checks_with_ci_controls,
    "checks_ci_controls",
    common::surface_scenes::checks_ci_controls
);
state!(
    checks_without_ci_controls,
    "checks_ci_unavailable",
    common::surface_scenes::checks_ci_unavailable
);
state!(
    ci_cancel_asks_first,
    "ci_cancel_confirm",
    common::surface_scenes::ci_cancel_confirm
);
state!(
    pull_request_conversation_with_links,
    "pr_conversation",
    common::surface_scenes::pr_conversation
);
state!(
    pull_request_conversation_stale,
    "pr_conversation_stale",
    common::surface_scenes::pr_conversation_stale
);
state!(
    panel_changes_context_menu,
    "panel_file_menu",
    common::surface_scenes::panel_file_menu
);
state!(
    panel_discard_confirmation,
    "panel_discard_confirm",
    common::surface_scenes::panel_discard_confirm
);
state!(
    queues_and_issues,
    "queues_issues",
    common::surface_scenes::queues_open
);
state!(
    account_usage_overlay,
    "usage",
    common::surface_scenes::usage_open
);
state!(
    calendar_month_overlay,
    "calendar",
    common::surface_scenes::calendar_open
);
state!(
    calendar_stale_overlay,
    "calendar_stale",
    common::surface_scenes::calendar_stale
);
state!(
    calendar_refused_overlay,
    "calendar_refused",
    common::surface_scenes::calendar_refused
);
state!(
    theme_builder_overlay,
    "theme_builder",
    common::surface_scenes::theme_builder
);
state!(
    theme_builder_invalid_overlay,
    "theme_builder_invalid",
    common::surface_scenes::theme_builder_invalid
);
state!(
    bindings_picker_overlay,
    "bindings_picker",
    common::surface_scenes::bindings_picker
);
state!(
    launch_picker_overlay,
    "launch_picker",
    common::surface_scenes::launch_picker
);
state!(
    launch_exec_refused_overlay,
    "launch_exec_refused",
    common::surface_scenes::launch_exec_refused
);
state!(
    global_search_overlay,
    "global_search",
    common::surface_scenes::global_search
);
state!(
    search_replace_confirmation,
    "search_replace_confirm",
    common::surface_scenes::search_replace_confirm
);
state!(
    search_replace_applied_overlay,
    "search_replace_applied",
    common::surface_scenes::search_replace_applied
);
state!(
    search_replace_stale_overlay,
    "search_replace_stale",
    common::surface_scenes::search_replace_stale
);
state!(
    search_invalid_glob_overlay,
    "search_invalid_glob",
    common::surface_scenes::search_invalid_glob
);
state!(
    panel_with_the_keyboard_on_a_file,
    "panel_focused",
    common::surface_scenes::panel_focused
);
state!(
    panel_with_the_keyboard_on_the_pull_request,
    "panel_focused_pr",
    common::surface_scenes::panel_focused_pr
);
state!(
    usage_overlay_when_the_topic_is_refused,
    "usage_refused",
    common::surface_scenes::usage_refused
);
state!(
    pipeline_board_overlay,
    "pipeline",
    common::surface_scenes::pipeline_open
);
state!(
    pipeline_board_stale,
    "pipeline_stale",
    common::surface_scenes::pipeline_stale
);
state!(
    pipeline_board_refused,
    "pipeline_refused",
    common::surface_scenes::pipeline_refused
);
state!(
    pipeline_board_empty,
    "pipeline_empty",
    common::surface_scenes::pipeline_empty
);
state!(
    shares_overlay,
    "shares",
    common::surface_scenes::shares_open
);
state!(
    shares_refused,
    "shares_refused",
    common::surface_scenes::shares_refused
);
state!(
    shares_empty,
    "shares_empty",
    common::surface_scenes::shares_empty
);
state!(
    paste_register_picker,
    "register_picker",
    common::surface_scenes::register_picker
);
state!(
    usage_overlay_scrolled_to_its_lower_accounts,
    "usage_scrolled",
    common::surface_scenes::usage_scrolled
);
state!(
    monitor_over_a_stale_scrape_with_too_few_frames_for_a_cost,
    "monitor_stale",
    common::surface_scenes::monitor_stale
);
/// The panel in windows too short for it, walked to its last item: the
/// column scrolled, the focus ring on a row that is on screen.
#[test]
fn panel_scrolled_to_the_last_item() {
    for (w, h, s) in [(1280, 400, 1.0), (1273, 520, 1.25)] {
        let mut r = Rig::new(w, h, s);
        common::surface_scenes::panel_scrolled(&mut r);
        r.settle(80);
        check_png(
            "golden",
            &format!("panel_scrolled_{}", tag(w, h, s)),
            &r.cpu(),
        );
    }
}
state!(
    metrics_and_client_monitor_overlay,
    "monitor",
    common::surface_scenes::monitor_open
);
state!(
    toasts_and_status_widgets,
    "toasts",
    common::surface_scenes::toasts_and_widgets
);

/// The same state renders to the same pixels twice (no clock, no hash-order
/// dependence): the precondition for every golden above.
#[test]
fn rendering_is_deterministic() {
    let render = || {
        let mut r = Rig::new(1280, 800, 1.0);
        r.attach_demo("build-7f3a", 14);
        r.open_demo_shell(UiAction::SplitRight);
        r.settle(80);
        r.cpu()
    };
    assert!(render() == render(), "two renders of the same state differ");
}

/// A frame built incrementally (pane output after the first frame) equals the
/// frame a from-scratch rebuild draws: what the retained scene shows is what
/// the state says.
#[test]
fn an_incremental_frame_matches_a_full_rebuild() {
    let mut r = Rig::new(1280, 800, 1.0);
    let p = r.attach_demo("build-7f3a", 8);
    r.settle(80);
    r.output(p, b"\x1b[1;32m   Compiling\x1b[0m thegn-gui v0.1.0\r\n\x1b[1;32m   Compiling\x1b[0m thegn-gfx v0.1.0\r\n");
    r.settle(80);
    let incremental = r.cpu();
    let rebuilt = r.from_scratch();
    let (max, over) = incremental.diff(&rebuilt, 0).expect("same size");
    assert_eq!(
        over, 0,
        "{over} pixels differ between the incremental frame and a full rebuild (max delta {max})"
    );
}

/// A smooth-scroll glide moves the grid by a fraction of a row inside a clip
/// that is the grid's own rect, which used to leave a strip of the pane's edge
/// showing the chrome behind it. Every pixel of that strip must be the
/// terminal background (a theme whose terminal background differs from the
/// chrome's, so a bare chrome pixel cannot pass for it).
#[test]
fn a_sub_row_glide_leaves_no_uncovered_strip_at_the_pane_edge() {
    use thegn_gfx::Rgba;
    let marker = Rgba::rgb8(0x12, 0x34, 0x56);
    let want = [0x12, 0x34, 0x56, 0xff];
    let mut r = Rig::new(1280, 800, 1.0);
    r.app.theme.term_bg = marker;
    // An interactive pane: its grid fills the content rect to within a cell.
    let p = r.open_demo_shell(UiAction::NewSession);
    r.settle(80);
    let content = r
        .app
        .layout()
        .panes
        .iter()
        .find(|g| g.id == p)
        .expect("the pane is laid out")
        .content;
    let (x0, x1) = (content.x as u32, (content.x + content.w) as u32);
    let cell = r.app.panes[&p]
        .drawn_cell
        .get()
        .expect("the pane was drawn");

    // The premise: with no glide a blank cell (top right, past the prompt)
    // draws the terminal background.
    let rest = r.cpu();
    let (px, py) = (
        (content.x + content.w - 2.0 * cell.0) as u32,
        content.y as u32 + 2,
    );
    assert_eq!(
        rest.pixel(px, py),
        want,
        "blank cells draw the terminal background"
    );

    for frac in [0.5f32, -0.5] {
        r.app.panes.get_mut(&p).expect("pane").scroll_frac = frac;
        // Output damages the pane, so the next frame repaints it with the glide.
        r.output(p, b"\x1b[0m");
        r.settle(80);
        let f = r.cpu();
        let glide = (frac * cell.1).round();
        let (y0, y1) = if glide > 0.0 {
            (content.y as u32, (content.y + glide) as u32)
        } else {
            (
                (content.y + content.h + glide) as u32,
                (content.y + content.h) as u32,
            )
        };
        assert!(y1 > y0, "a half-row glide is at least a pixel");
        for y in y0..y1 {
            for x in x0..x1 {
                assert_eq!(
                    f.pixel(x, y),
                    want,
                    "frac {frac}: ({x},{y}) is not the terminal background"
                );
            }
        }
    }

    // Settled again: the fill goes away with the glide.
    r.app.panes.get_mut(&p).expect("pane").scroll_frac = 0.0;
    r.output(p, b"\x1b[0m");
    r.settle(80);
    assert!(
        r.scene.list(thegn_gui::view::pane_fill_list(p)).is_none(),
        "no fill list once the glide is over"
    );
}
