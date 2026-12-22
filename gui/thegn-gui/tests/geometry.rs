//! The text-geometry guard over every surface, at every scale and size.
//!
//! One rule set (`common::geometry`): no two drawn texts intersect, none
//! leaves the row or chip it is in, none leaves its modal box or the window.
//! It is computed from what the painter records, so a surface added tomorrow
//! is covered by being in [`all_scenes`] — and the list below is the list of
//! surfaces: palettes, pickers, queues, checks, inbox, help, keymap, the
//! sidebar, the panel, settings, dialogs, menus, toasts.
//!
//! Scales 1.0, 1.25, 1.5, 2.0 and 2.65 against the three golden window sizes
//! and 1273x871 (the browser size that exposed the account picker's overlap).
//! A scene that cannot even be set up at a size (a window too small for the
//! sidebar a scene drives) is skipped there and counted, never at the three
//! golden sizes.
//!
//! A failure prints every distinct violation (surface, rule, texts, rects) so
//! one run is enough to fix them all.

// The per-scale tally goes to stderr for the developer reading the run.
#![allow(clippy::disallowed_macros)]

mod common;

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};

use common::geometry::{ZoneRecord, check};
use common::{Rig, scenes, surface_scenes as ss, type_text};
use thegn_gfx::ListId;
use thegn_gui::actions::UiAction;
use thegn_gui::app::UiEvent;
use thegn_gui::demo;
use thegn_gui::net::{DaemonFeatures, NetEvent};
use thegn_term::input::Key;

const SCALES: [f32; 5] = [1.0, 1.25, 1.5, 2.0, 2.65];
const SIZES: [(u32, u32); 4] = [(1280, 800), (1600, 1000), (955, 654), (1273, 871)];
/// The sizes the goldens use: a scene must build at these.
const GOLDEN: [(u32, u32); 3] = [(1280, 800), (1600, 1000), (955, 654)];

type Build = fn(&mut Rig);

fn v1(r: &mut Rig) {
    r.update(UiEvent::Net(NetEvent::Features(DaemonFeatures {
        views_v1: true,
        observer_readonly: true,
        sidebar_v1: true,
        ..Default::default()
    })));
    r.update(UiEvent::Net(NetEvent::sidebar(demo::sidebar_detail())));
}

fn go_to(r: &mut Rig, dir: &str) {
    r.act(UiAction::FocusSidebar);
    for _ in 0..12 {
        if r.app.panel_worktree().is_some_and(|p| p.ends_with(dir)) {
            return;
        }
        r.act(UiAction::NextWorktree);
    }
    panic!("no worktree {dir}");
}

fn bindings(r: &mut Rig, action: UiAction) {
    ss::calm(r);
    let fx = r.act(action);
    let (worktree, req) = fx
        .into_iter()
        .find_map(|e| match e {
            thegn_gui::app::Effect::Net(thegn_gui::net::NetCmd::BindingsList { worktree, req }) => {
                Some((worktree, req))
            }
            _ => None,
        })
        .expect("picker opened");
    r.update(UiEvent::Net(NetEvent::BindingsList {
        req,
        result: Ok(demo::bindings::snapshot(worktree)),
    }));
}

/// Settings tab `n` (Tab key presses from the first).
fn settings_tab(r: &mut Rig, n: usize) {
    ss::calm(r);
    r.act(UiAction::OpenSettings);
    for _ in 0..n {
        ss::press(r, Key::Tab);
    }
}

/// The help page `n` entries down the contents, opened.
fn help_page(r: &mut Rig, n: usize) {
    ss::calm(r);
    r.act(UiAction::OpenHelp);
    for _ in 0..n {
        ss::press(r, Key::Down);
    }
    ss::press(r, Key::Enter);
}

fn palette_all(r: &mut Rig) {
    r.attach_demo("agent-2c91", 30);
    r.act(UiAction::OpenPalette);
}

/// Every surface the guard covers.
fn all_scenes() -> Vec<(&'static str, Build)> {
    vec![
        ("empty", scenes::empty),
        ("one_pane", scenes::one_pane),
        ("three_panes", scenes::three_panes),
        ("sync_panes", ss::sync_panes),
        ("touch_accessory_row", scenes::touch_accessory_row),
        ("panel_errors", scenes::panel_errors_state),
        ("disconnected", scenes::disconnected),
        ("search", scenes::search_open),
        ("global_search", ss::global_search),
        ("search_replace_confirm", ss::search_replace_confirm),
        ("search_replace_applied", ss::search_replace_applied),
        ("search_replace_stale", ss::search_replace_stale),
        ("search_invalid_glob", ss::search_invalid_glob),
        ("pair_confirm", scenes::pair_confirm),
        ("palette_filtered", scenes::palette),
        ("palette_detach", scenes::palette_detach),
        ("palette_all", palette_all),
        ("palette_pull_request", ss::palette_pull_request_ranked),
        ("bindings_account", ss::bindings_picker),
        ("launch_picker", ss::launch_picker),
        ("launch_exec_refused", ss::launch_exec_refused),
        ("bindings_bundle", |r| bindings(r, UiAction::SwitchBundle)),
        ("bindings_identity", |r| {
            bindings(r, UiAction::SwitchIdentity)
        }),
        ("register_picker", ss::register_picker),
        ("queues_issues", ss::queues_open),
        ("checks_logs", ss::checks_open),
        ("pull_request", ss::pr_open),
        ("diff", ss::diff_open),
        ("diff_git_index", ss::diff_git_index),
        ("diff_staged_view", ss::diff_staged_view),
        ("diff_discard_confirm", ss::diff_discard_confirm),
        ("diff_discard_report", ss::diff_discard_report),
        ("diff_stage_in_flight", ss::diff_stage_in_flight),
        ("checks_ci_controls", ss::checks_ci_controls),
        ("checks_ci_unavailable", ss::checks_ci_unavailable),
        ("ci_cancel_confirm", ss::ci_cancel_confirm),
        ("pr_conversation", ss::pr_conversation),
        ("pr_conversation_stale", ss::pr_conversation_stale),
        ("panel_file_menu", ss::panel_file_menu),
        ("panel_discard_confirm", ss::panel_discard_confirm),
        ("diff_side_by_side", ss::diff_side_by_side_open),
        ("diff_commit_editor", ss::diff_commit_editor_focused),
        ("diff_list", ss::diff_list_focused),
        ("diff_stale", ss::diff_stale),
        ("git_sync_confirmation", ss::git_sync_confirmation),
        ("inbox", ss::inbox_open),
        ("inbox_daemon", ss::inbox_daemon),
        (
            "inbox_notifications_refused",
            ss::inbox_notifications_refused,
        ),
        ("help_welcome", ss::help_open),
        ("help_search", ss::help_search),
        ("help_keys", ss::help_keys),
        ("help_page_3", |r| help_page(r, 3)),
        ("help_page_6", |r| help_page(r, 6)),
        ("keymap_all", |r| {
            ss::calm(r);
            r.act(UiAction::OpenKeymap);
        }),
        ("keymap_filtered", ss::keymap_open),
        ("settings_theme", ss::settings_themes),
        ("settings_display", |r| settings_tab(r, 1)),
        ("settings_terminal", ss::settings_terminal),
        ("settings_keyboard", ss::settings_keyboard),
        ("usage", ss::usage_open),
        ("usage_refused", ss::usage_refused),
        ("monitor", ss::monitor_open),
        ("calendar", ss::calendar_open),
        ("calendar_stale", ss::calendar_stale),
        ("calendar_refused", ss::calendar_refused),
        ("theme_builder", ss::theme_builder),
        ("theme_builder_invalid", ss::theme_builder_invalid),
        ("monitor_stale", ss::monitor_stale),
        ("usage_scrolled", ss::usage_scrolled),
        ("pipeline", ss::pipeline_open),
        ("pipeline_stale", ss::pipeline_stale),
        ("pipeline_refused", ss::pipeline_refused),
        ("pipeline_empty", ss::pipeline_empty),
        ("shares", ss::shares_open),
        ("shares_refused", ss::shares_refused),
        ("shares_empty", ss::shares_empty),
        ("panel_scrolled", ss::panel_scrolled),
        ("toasts", ss::toasts_and_widgets),
        ("stale_panel", ss::stale_panel),
        ("git_outcome_unknown", ss::git_outcome_unknown),
        ("panel_unreadable", ss::panel_unreadable),
        ("panel_unreadable_empty", ss::panel_unreadable_empty),
        ("pipeline_unreadable", ss::pipeline_unreadable),
        ("panel_focused", ss::panel_focused),
        ("panel_focused_pr", ss::panel_focused_pr),
        ("sidebar_detail", |r| {
            v1(r);
            r.act(UiAction::FocusSidebar);
        }),
        ("sidebar_filter", |r| {
            v1(r);
            r.act(UiAction::FocusSidebar);
            type_text(r, "/");
            type_text(r, "river");
        }),
        ("sidebar_menu", |r| {
            v1(r);
            go_to(r, "merry-stream");
            r.act(UiAction::SidebarMenu);
        }),
        ("dialog_new_worktree", |r| {
            v1(r);
            r.act(UiAction::NewWorktree);
            type_text(r, "tg/feature-x");
        }),
        ("dialog_close", |r| {
            v1(r);
            go_to(r, "merry-stream");
            r.act(UiAction::CloseWorktree);
        }),
        ("dialog_folder", |r| {
            v1(r);
            go_to(r, "quiet-river");
            r.act(UiAction::MoveWorktreeToFolder);
            type_text(r, "do");
        }),
    ]
}

/// One scene at one size and scale: every distinct violation, keyed so the
/// same fault at several sizes reports once.
fn violations(build: Build, (w, h): (u32, u32), scale: f32) -> Option<Vec<(String, String)>> {
    let built = catch_unwind(AssertUnwindSafe(|| {
        let mut r = Rig::new(w, h, scale);
        r.app.set_reduced_motion(true);
        r.view.set_trace(true);
        build(&mut r);
        r.settle(80);
        r.frame();
        r
    }));
    let r = built.ok()?;
    let map = r.view.hit_map().lock().clone();
    let mut out = Vec::new();
    for n in 10..70u32 {
        let Some(zone) = map.zone(n) else { continue };
        let runs = r.view.trace(ListId::Zone(n));
        let rec = ZoneRecord {
            zone: n,
            runs,
            regions: &zone.regions,
            clip: zone.clip,
        };
        for v in check(&rec, (w as f32, h as f32)) {
            out.push((
                format!("zone {} {:?}", v.zone, v.rule),
                format!("{} @{w}x{h}@{scale}", v.detail),
            ));
        }
    }
    Some(out)
}

fn run_at(scale: f32) {
    let mut found: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    let mut skipped = Vec::new();
    let mut cells = 0usize;
    for (name, build) in all_scenes() {
        for size in SIZES {
            match violations(build, size, scale) {
                None => {
                    assert!(
                        !GOLDEN.contains(&size),
                        "scene `{name}` cannot be built at the golden size {size:?}@{scale}"
                    );
                    skipped.push(format!("{name}@{size:?}"));
                }
                Some(vs) => {
                    cells += 1;
                    for (rule, detail) in vs {
                        // Key by what failed (texts and rule), not where: the
                        // same fault at four sizes is one finding.
                        let key = detail.split(" @").next().unwrap_or(&detail).to_string();
                        found
                            .entry((format!("{name}: {rule}"), key))
                            .or_default()
                            .push(detail);
                    }
                }
            }
        }
    }
    eprintln!(
        "geometry@{scale}: {cells} scene/size cells checked, {} skipped (scene cannot be built at that size)",
        skipped.len()
    );
    if !found.is_empty() {
        let mut msg = format!(
            "{} distinct text-geometry violations at scale {scale}:\n",
            found.len()
        );
        for ((what, _), at) in &found {
            msg.push_str(&format!("  {what}: {} (x{})\n", at[0], at.len()));
        }
        panic!("{msg}");
    }
}

#[test]
fn text_geometry_holds_at_scale_1_00() {
    run_at(1.0);
}

#[test]
fn text_geometry_holds_at_scale_1_25() {
    run_at(1.25);
}

#[test]
fn text_geometry_holds_at_scale_1_50() {
    run_at(1.5);
}

#[test]
fn text_geometry_holds_at_scale_2_00() {
    run_at(2.0);
}

#[test]
fn text_geometry_holds_at_scale_2_65() {
    run_at(2.65);
}

/// Every scale in [`SCALES`] has its test above (the list cannot drift from
/// the tests silently).
#[test]
fn every_scale_is_tested() {
    assert_eq!(SCALES, [1.0, 1.25, 1.5, 2.0, 2.65]);
}

/// The guard is not vacuous: the surfaces it covers draw text, and the
/// account picker's two-line rows are among it (the regression that made the
/// guard).
#[test]
fn the_guard_sees_text_in_the_surfaces_it_covers() {
    let mut r = Rig::new(1280, 800, 1.0);
    r.view.set_trace(true);
    r.app.set_reduced_motion(true);
    ss::bindings_picker(&mut r);
    r.settle(80);
    r.frame();
    let runs = r.view.trace(thegn_gui::view::ids::SURFACE);
    assert!(
        runs.iter().any(|t| t.text.contains("Not signed in")),
        "{:?}",
        runs.iter().map(|t| &t.text).collect::<Vec<_>>()
    );
    assert!(runs.iter().all(|t| t.line_h > 0.0 && t.w >= 0.0));
}
