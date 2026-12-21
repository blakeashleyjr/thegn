//! The chrome surfaces painted and driven through the pointer: each box is a
//! modal layer, its controls are where they are painted, a click does what the
//! control says, toasts and the status bar's widgets show and go.
//!
//! Every test turns the view's memo verification on: a surface whose paint
//! depended on something its zone did not hash would panic naming the zone.

mod common;

use common::surface_scenes::{
    bindings_picker, calm, checks_open, diff_open, diff_side_by_side_open, pr_open, press,
    press_with, queues_open,
};
use common::{Rig, type_text};
use thegn_gfx::{ListId, Rect};
use thegn_gui::actions::UiAction;
use thegn_gui::app::{PointerButton, UiEvent};
use thegn_gui::hit::Hit;
use thegn_gui::net::{NetEvent, Topic, ViewBody};
use thegn_gui::surfaces::toast::Level;
use thegn_gui::surfaces::{Overlay, SurfaceHit};
use thegn_gui::view::ids;
use thegn_term::input::{Key, Mods};

fn rig() -> Rig {
    let mut r = Rig::new(1280, 800, 1.0);
    r.view.set_verify_memo(true);
    r.attach_demo("build-7f3a", 14);
    calm(&mut r);
    r
}

/// The panes a batch of effects sends input to, in order.
fn routed(effects: &[thegn_gui::app::Effect]) -> Vec<thegn_ui_core::PaneId> {
    effects
        .iter()
        .filter_map(|effect| match effect {
            thegn_gui::app::Effect::Net(
                thegn_gui::net::NetCmd::Input { pane, .. }
                | thegn_gui::net::NetCmd::Paste { pane, .. },
            ) => Some(*pane),
            _ => None,
        })
        .collect()
}

/// An observer and two interactive shells in one tab, sync on, the last shell focused.
fn synced() -> (Rig, thegn_ui_core::PaneId, [thegn_ui_core::PaneId; 2]) {
    let mut r = rig();
    let observer = r
        .app
        .panes
        .keys()
        .copied()
        .next()
        .expect("an attached pane");
    let first = r.open_demo_shell(UiAction::SplitRight);
    let second = r.open_demo_shell(UiAction::SplitDown);
    open(&mut r, UiAction::OpenPalette);
    type_text(&mut r, "sync");
    press(&mut r, Key::Enter);
    r.act(UiAction::FocusCenter);
    (r, observer, [first, second])
}

#[test]
fn sync_panes_is_palette_reachable_and_mirrors_typing_to_interactive_panes_only() {
    let (mut r, observer, shells) = synced();
    assert!(r.app.sync_panes);
    assert!(
        r.app.palette.is_none(),
        "running the action closes the palette"
    );
    assert!(!r.app.panes[&observer].interactive);
    let mut sent = routed(&r.update(UiEvent::Ime("status --short".into())));
    sent.sort_unstable();
    let mut want = shells.to_vec();
    want.sort_unstable();
    assert_eq!(
        sent, want,
        "typed text reaches each interactive pane once and no observer"
    );
    let key = thegn_gui::app::KeyInput {
        key: Some(Key::Char('x')),
        text: Some("x".into()),
        mods: Mods::NONE,
    };
    let mut keyed = routed(&r.update(UiEvent::Key(key)));
    keyed.sort_unstable();
    assert_eq!(keyed, want, "a key press is mirrored the same way");
}

#[test]
fn a_paste_goes_to_the_focused_pane_only_and_says_so() {
    let (mut r, _, shells) = synced();
    let focused = r.app.tab().expect("a tab").focus;
    assert!(shells.contains(&focused));
    let sent = routed(&r.update(UiEvent::Paste("rm -rf build\n".into())));
    assert_eq!(sent, [focused], "paste is never fanned out");
    assert!(r.app.sync_panes, "pasting does not end sync");
    assert!(
        r.app
            .notice
            .as_deref()
            .is_some_and(|n| n.contains("focused pane only")),
        "{:?}",
        r.app.notice
    );
}

#[test]
fn typing_in_a_focused_observer_sends_nothing_even_with_sync_on() {
    let (mut r, observer, _) = synced();
    r.act(UiAction::FocusPane(thegn_ui_core::center::Move::Left));
    assert_eq!(r.app.tab().expect("a tab").focus, observer);
    assert!(!r.app.panes[&observer].interactive);
    assert!(routed(&r.update(UiEvent::Ime("ls".into()))).is_empty());
}

#[test]
fn synchronized_typing_excludes_an_interactive_pin_hidden_with_the_strip() {
    let (mut r, _, shells) = synced();
    let hidden_pin = r.app.tab().unwrap().focus;
    r.act(UiAction::PinFocused);
    r.act(UiAction::ToggleStrip);
    assert_ne!(
        r.app.tab().unwrap().focus,
        hidden_pin,
        "hiding restores focus to a visible pane"
    );
    open(&mut r, UiAction::OpenPalette);
    type_text(&mut r, "Focus panes");
    press(&mut r, Key::Enter);
    assert_ne!(
        r.app.tab().unwrap().focus,
        hidden_pin,
        "palette focus cannot select the hidden pin"
    );
    let sent = routed(&r.update(UiEvent::Ime("status --short".into())));
    assert!(
        !sent.contains(&hidden_pin),
        "sync must exclude hidden pins: {sent:?}"
    );
    assert_eq!(
        sent,
        [shells.into_iter().find(|pane| *pane != hidden_pin).unwrap()]
    );
    r.attach_demo("logs-55e0", 5);
    r.settle(20);
    click(&mut r, Hit::Tab(0));
    assert_ne!(
        r.app.tab().unwrap().focus,
        hidden_pin,
        "clicking back to a tab cannot focus its hidden pin"
    );
}

#[test]
fn sync_ends_when_the_tab_changes() {
    let (mut r, _, _) = synced();
    r.attach_demo("logs-55e0", 5);
    r.act(UiAction::PrevTab);
    r.act(UiAction::NextTab);
    assert!(!r.app.sync_panes, "another tab was shown");
    assert!(
        r.app
            .notice
            .as_deref()
            .is_some_and(|n| n.contains("tab changed")),
        "{:?}",
        r.app.notice
    );
    assert!(routed(&r.update(UiEvent::Ime("ls".into()))).len() <= 1);
}

#[test]
fn sync_ends_when_a_pane_joins_the_tab() {
    let (mut r, _, _) = synced();
    r.open_demo_shell(UiAction::SplitDown);
    assert!(!r.app.sync_panes);
    assert!(
        r.app
            .notice
            .as_deref()
            .is_some_and(|n| n.contains("new pane joined")),
        "{:?}",
        r.app.notice
    );
}

fn surface(h: SurfaceHit) -> Hit {
    Hit::Surface(h)
}

/// Where `hit` is painted now (its on-screen rectangle).
fn rect_of(r: &Rig, hit: Hit) -> Option<Rect> {
    r.view
        .hit_map()
        .lock()
        .iter()
        .find(|(_, reg, _)| reg.hit == hit)
        .map(|(_, _, rect)| rect)
}

fn click_at(r: &mut Rig, x: f32, y: f32) {
    r.update(UiEvent::PointerMoved { x, y });
    r.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: true,
    });
    r.update(UiEvent::Button {
        button: PointerButton::Left,
        pressed: false,
    });
    r.frame();
}

fn click(r: &mut Rig, hit: Hit) {
    let rect = rect_of(r, hit).unwrap_or_else(|| panic!("{hit:?} is not painted"));
    click_at(r, rect.x + rect.w / 2.0, rect.y + rect.h / 2.0);
}

fn open(r: &mut Rig, action: UiAction) {
    r.act(action);
    r.settle(20);
}

fn list_has_quads(r: &Rig, id: ListId) -> bool {
    r.scene
        .list(id)
        .is_some_and(|l| l.quads().iter().any(|q| !q.is_empty()))
}

#[test]
fn every_surface_is_a_modal_box_inside_the_window_over_the_scrim() {
    for action in [
        UiAction::OpenHelp,
        UiAction::OpenSettings,
        UiAction::OpenKeymap,
        UiAction::OpenInbox,
        UiAction::ShowDiff,
        UiAction::OpenPr,
        UiAction::OpenCi,
        UiAction::OpenMergeQueue,
    ] {
        let mut r = rig();
        open(&mut r, action.clone());
        assert_eq!(
            r.view.hit_map().lock().modal(),
            Some(ids::SURFACE_ZONE),
            "{action:?}"
        );
        assert!(
            list_has_quads(&r, ids::SURFACE),
            "{action:?}: the box is painted"
        );
        assert!(
            list_has_quads(&r, ids::SCRIM),
            "{action:?}: over the shared scrim"
        );
        let win = Rect::new(0.0, 0.0, 1280.0, 800.0);
        let map = r.view.hit_map().lock().clone();
        let mut n = 0;
        for (zone, reg, rect) in map.iter() {
            if zone != ids::SURFACE_ZONE {
                continue;
            }
            n += 1;
            assert!(
                rect.x >= -0.5
                    && rect.y >= -0.5
                    && rect.x + rect.w <= win.w + 0.5
                    && rect.y + rect.h <= win.h + 0.5,
                "{action:?}: {:?} at {rect:?} leaves the window",
                reg.hit
            );
        }
        // A review surface still waiting for its data has only the close
        // button and the box itself.
        let wanted = if matches!(
            action,
            UiAction::ShowDiff | UiAction::OpenPr | UiAction::OpenCi | UiAction::OpenMergeQueue
        ) {
            2
        } else {
            4
        };
        assert!(
            n >= wanted,
            "{action:?}: the box registered its controls ({n})"
        );
        // The panes under the scrim are unreachable.
        let (h, _) = thegn_gui::hit::probe(&r.app, 640.0, 400.0);
        assert!(
            matches!(h, Hit::Surface(_)),
            "{action:?}: the centre of the window is the box, not a pane: {h:?}"
        );
    }
}

#[test]
fn the_close_button_and_the_scrim_close_a_surface() {
    let mut r = rig();
    open(&mut r, UiAction::OpenKeymap);
    click(&mut r, surface(SurfaceHit::Close));
    assert!(r.app.overlay().is_none());
    open(&mut r, UiAction::OpenInbox);
    click_at(&mut r, 5.0, 5.0);
    assert!(r.app.overlay().is_none(), "a click on the scrim closes it");
    r.settle(20);
    assert!(r.scene.list(ids::SURFACE).is_none(), "and its list is gone");
}

#[test]
fn settings_controls_do_what_they_say_and_what_they_do_is_saved() {
    let mut r = rig();
    open(&mut r, UiAction::OpenSettings);
    // Terminal tab: copy on select is the second switch.
    click(&mut r, surface(SurfaceHit::Tab(2)));
    click(&mut r, surface(SurfaceHit::Control(1)));
    assert!(r.app.copy_on_select);
    assert!(
        r.app.prefs().copy_on_select,
        "what is in force is what would be saved"
    );
    // Keyboard tab: app keys first, and the masthead says so.
    click(&mut r, surface(SurfaceHit::Tab(3)));
    click(&mut r, surface(SurfaceHit::Control(0)));
    assert!(r.app.bindings().app_first);
    // Display tab: the font steps up through its button and the view follows.
    click(&mut r, surface(SurfaceHit::Tab(1)));
    let before = r.app.mono_px;
    click(&mut r, surface(SurfaceHit::StepUp(0)));
    assert_eq!(r.app.mono_px, before + 1.0);
    assert_eq!(
        r.app.cell,
        r.view.cell_size(&mut r.text),
        "the terminal cell follows the font"
    );
    click(&mut r, surface(SurfaceHit::StepDown(2)));
    assert_eq!(r.app.surfaces.latency, thegn_gfx::LatencyMode::LowLatency);
}

#[test]
fn a_theme_row_click_previews_and_keeps_that_theme_and_the_whole_ui_repaints() {
    let mut r = rig();
    open(&mut r, UiAction::OpenSettings);
    let before = r.cpu();
    click(&mut r, surface(SurfaceHit::Row(4)));
    let want = thegn_proto::theme::PRESETS[4];
    assert_eq!(r.app.theme.name, want);
    assert_eq!(
        r.app.prefs().theme.as_deref(),
        Some(want),
        "kept: it will be saved"
    );
    r.settle(20);
    let after = r.cpu();
    let (_, differing) = after.diff(&before, 0).expect("same size");
    assert!(
        differing > 10_000,
        "a new theme repaints the interface ({differing} pixels)"
    );
}

#[test]
fn the_help_follows_links_goes_back_and_scrolls_with_the_wheel() {
    let mut r = rig();
    open(&mut r, UiAction::OpenHelp);
    // Start from the welcome page.
    press_with(&mut r, Key::Home, Mods::CTRL);
    press(&mut r, Key::Enter);
    r.settle(20);
    let Some(Overlay::Help(h)) = r.app.overlay() else {
        panic!("help")
    };
    assert_eq!(h.cat[h.page].id, "index");
    assert!(
        h.link_count() > 5,
        "the page was laid out and its links measured ({})",
        h.link_count()
    );
    let (first, back) = (h.page, h.back.len());
    click(&mut r, surface(SurfaceHit::Link(0)));
    let Some(Overlay::Help(h)) = r.app.overlay() else {
        panic!("help")
    };
    assert_ne!(h.page, first, "following a link opened another page");
    assert_eq!(h.back.len(), back + 1, "and the page we left is remembered");
    // Alt+Left goes back.
    press_with(&mut r, Key::Left, Mods::ALT);
    let Some(Overlay::Help(h)) = r.app.overlay() else {
        panic!("help")
    };
    assert_eq!(h.page, first);
    // The wheel over the page scrolls it, within what was measured.
    r.settle(20);
    let g = r.app.surface_geom().expect("geometry");
    r.update(UiEvent::PointerMoved {
        x: g.body.x + g.body.w / 2.0,
        y: g.body.y + g.body.h / 2.0,
    });
    r.update(UiEvent::Wheel {
        dx: 0.0,
        dy: -400.0,
        pixels: true,
    });
    r.settle(20);
    let Some(Overlay::Help(h)) = r.app.overlay() else {
        panic!("help")
    };
    assert!(
        h.scroll > 0.0 && h.scroll <= h.max_scroll(),
        "scrolled to {} of {}",
        h.scroll,
        h.max_scroll()
    );
}

#[test]
fn typing_in_the_help_searches_and_enter_opens_the_first_result_at_its_match() {
    let mut r = rig();
    open(&mut r, UiAction::OpenHelp);
    type_text(&mut r, "sandbox");
    r.settle(20);
    {
        let Some(Overlay::Help(h)) = r.app.overlay() else {
            panic!("help")
        };
        assert!(h.results.as_ref().is_some_and(|x| !x.is_empty()));
    }
    press(&mut r, Key::Enter);
    r.settle(40);
    let Some(Overlay::Help(h)) = r.app.overlay() else {
        panic!("help")
    };
    assert_eq!(h.cat[h.page].id, "sandboxing");
    assert!(
        !h.want_match,
        "the jump to the first match happened once the page was measured"
    );
}

#[test]
fn the_keymap_viewer_selects_a_row_with_a_click() {
    let mut r = rig();
    open(&mut r, UiAction::OpenKeymap);
    click(&mut r, surface(SurfaceHit::Row(5)));
    let Some(Overlay::Keymap(k)) = r.app.overlay() else {
        panic!("keymap")
    };
    assert_eq!(k.sel, 5);
}

#[test]
fn the_inbox_buttons_mark_and_clear() {
    let mut r = rig();
    r.app.notify(Level::Warn, "one");
    r.app.notify(Level::Error, "two");
    open(&mut r, UiAction::OpenInbox);
    click(&mut r, surface(SurfaceHit::Action(0)));
    assert_eq!(r.app.surfaces.inbox.unread(), 0);
    click(&mut r, surface(SurfaceHit::Action(1)));
    assert!(r.app.surfaces.inbox.is_empty());
}

#[test]
fn toasts_stack_in_the_corner_dismiss_on_a_click_and_leave_no_list_behind() {
    let mut r = rig();
    r.app.notify(Level::Warn, "kill refused: observer pane");
    r.app.notify(Level::Success, "Copied 3 lines");
    r.settle(20);
    assert!(list_has_quads(&r, ids::TOASTS));
    let win = Rect::new(0.0, 0.0, 1280.0, 800.0);
    let a = rect_of(&r, surface(SurfaceHit::Toast(0))).expect("toast 0");
    let b = rect_of(&r, surface(SurfaceHit::Toast(1))).expect("toast 1");
    assert!(b.y > a.y, "the newest is lowest");
    for t in [a, b] {
        assert!(
            t.x + t.w <= win.w && t.y + t.h <= win.h - 20.0,
            "{t:?} sits above the status bar"
        );
    }
    // The page below is still live around a toast: a pane click reaches the pane.
    let (h, _) = thegn_gui::hit::probe(&r.app, 640.0, 300.0);
    assert!(matches!(h, Hit::Pane(_)), "{h:?}");
    click(&mut r, surface(SurfaceHit::ToastClose(0)));
    assert_eq!(r.app.surfaces.toasts.items().len(), 1);
    click(&mut r, surface(SurfaceHit::Toast(0)));
    r.settle(20);
    assert!(r.app.surfaces.toasts.is_empty());
    assert!(
        r.scene.list(ids::TOASTS).is_none(),
        "the list is dropped with the last toast"
    );
    assert_eq!(r.app.surfaces.inbox.len(), 2, "dismissed is not deleted");
}

#[test]
fn the_status_bar_shows_the_widgets_from_the_topics_and_sheds_them_when_it_is_narrow() {
    let mut r = rig();
    r.view.set_trace(true);
    let feed = |r: &mut Rig| {
        for (topic, body) in [
            (
                Topic::Weather,
                ViewBody::Weather(Some(thegn_gui::demo::widgets::weather())),
            ),
            (
                Topic::Metrics,
                ViewBody::Metrics(thegn_gui::demo::widgets::metrics()),
            ),
            (
                Topic::Usage,
                ViewBody::Usage(thegn_gui::demo::widgets::usage()),
            ),
        ] {
            r.update(UiEvent::Net(NetEvent::View {
                topic,
                epoch: 1,
                rev: 1,
                stale: None,
                stale_since_ms: None,
                body,
            }));
        }
        r.frame();
    };
    let texts = |r: &Rig| -> Vec<String> {
        r.view
            .trace(ids::STATUS)
            .iter()
            .map(|t| t.text.clone())
            .collect()
    };
    feed(&mut r);
    let wide = texts(&r);
    for want in ["14\u{b0}C partly cloudy", "metrics 2/3", "codex 7d 95%"] {
        assert!(
            wide.iter().any(|t| t == want),
            "{want} is in the status bar: {wide:?}"
        );
    }
    // The inbox badge appears with the first unread message and goes when it is read.
    r.app.notify(Level::Error, "boom");
    r.frame();
    assert!(texts(&r).iter().any(|t| t == "1 new"));
    // A narrow window sheds the ambient ones first and keeps what it can.
    r.resize(560, 600);
    r.frame();
    let narrow = texts(&r);
    assert!(
        narrow.iter().any(|t| t == "1 new"),
        "the inbox outlasts the ambient widgets: {narrow:?}"
    );
    assert!(
        !narrow.iter().any(|t| t == "14\u{b0}C partly cloudy"),
        "the weather goes first: {narrow:?}"
    );
}

#[test]
fn app_keys_first_shows_a_masthead_chip_that_turns_it_off() {
    let mut r = rig();
    r.view.set_trace(true);
    r.act(UiAction::ToggleAppKeys);
    r.settle(20);
    let chips = r
        .view
        .trace(ids::MASTHEAD)
        .iter()
        .filter(|t| t.text == "APP KEYS")
        .count();
    assert_eq!(chips, 1, "the masthead names the mode");
    click(&mut r, surface(SurfaceHit::AppKeys));
    assert!(
        !r.app.bindings().app_first,
        "a click on the chip turns it off"
    );
    r.settle(20);
    assert!(
        rect_of(&r, surface(SurfaceHit::AppKeys)).is_none(),
        "and the chip goes"
    );
}

/// Each diff and review surface, with data in it: opened, walked with the
/// keyboard, still drawn, closed with Escape, and then quiet (no animation,
/// no deadline: the 0%-idle rule).
#[test]
fn the_diff_and_review_surfaces_open_with_data_navigate_by_keyboard_and_close_quietly() {
    type Scene = fn(&mut Rig);
    let scenes: [(&str, Scene); 6] = [
        ("diff", diff_open),
        ("diff side by side", diff_side_by_side_open),
        ("pull request", pr_open),
        ("checks", checks_open),
        ("queues", queues_open),
        ("bindings picker", bindings_picker),
    ];
    for (name, scene) in scenes {
        // No pane: a focused pane blinks its cursor, a legitimate standing
        // deadline that would hide a surface leaving one of its own.
        let mut r = Rig::new(1280, 800, 1.0);
        r.view.set_verify_memo(true);
        calm(&mut r);
        assert!(
            r.app.next_deadline().is_none(),
            "{name}: the pane-less app starts quiet"
        );
        scene(&mut r);
        r.settle(20);
        assert!(r.app.overlay().is_some(), "{name}: opened");
        assert!(list_has_quads(&r, ids::SURFACE), "{name}: the box is drawn");
        for k in [Key::Down, Key::Down, Key::Up, Key::PageDown, Key::PageUp] {
            press(&mut r, k);
        }
        r.settle(20);
        assert!(
            r.app.overlay().is_some(),
            "{name}: navigating keeps it open"
        );
        assert!(list_has_quads(&r, ids::SURFACE), "{name}: still drawn");
        press(&mut r, Key::Escape);
        r.settle(20);
        assert!(r.app.overlay().is_none(), "{name}: Escape closes it");
        assert!(
            r.scene.list(ids::SURFACE).is_none(),
            "{name}: its list is gone"
        );
        assert!(!r.app.animating(), "{name}: nothing animates after closing");
        assert!(
            r.app.next_deadline().is_none(),
            "{name}: a closed surface arms no deadline"
        );
    }
}
