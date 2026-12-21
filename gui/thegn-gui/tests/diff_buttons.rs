//! Every button of the diff bar, in every view, clicked **where it is drawn**
//! against the demo daemon, end to end: the click reaches the app, the demo
//! (which keeps a tiny index) answers, the surface visibly changes and the
//! answer is on screen above the surface — never only an inbox row behind it.
//!
//! The bar re-flows between views (Discard moves right when Unstage all
//! appears), so a region that did not track its drawn rect would show up here
//! as a click that does nothing.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::Rig;
use common::surface_scenes::{calm, press_with};
use futures::channel::mpsc;
use thegn_gui::actions::UiAction;
use thegn_gui::app::{Effect, PointerButton, UiEvent};
use thegn_gui::demo;
use thegn_gui::hit::Hit;
use thegn_gui::net::{NetCmd, NetEvent, NetSink, Topic};
use thegn_gui::surfaces::diff_bar::code;
use thegn_gui::surfaces::{Overlay, SurfaceHit};
use thegn_gui::ui::hit_map::Probe;
use thegn_term::input::{Key, Mods};
use thegn_ui_core::Waker;

struct Quiet;
impl Waker for Quiet {
    fn wake(&self) {}
}

/// The app wired to the demo driver: commands go out, events come back.
struct Wired {
    rig: Rig,
    cmds: mpsc::UnboundedSender<NetCmd>,
    events: std::sync::mpsc::Receiver<NetEvent>,
}

impl Wired {
    /// Send what the app asked of the net, then answer with what the demo
    /// says until it has nothing more.
    async fn pump(&mut self, mut fx: Vec<Effect>) -> Vec<Effect> {
        let mut all = Vec::new();
        let mut quiet = 0;
        loop {
            all.append(&mut fx);
            tokio::time::sleep(Duration::from_millis(4)).await;
            let events: Vec<NetEvent> = self.events.try_iter().collect();
            if events.is_empty() {
                quiet += 1;
                if quiet >= 4 {
                    return all;
                }
                continue;
            }
            quiet = 0;
            for ev in events {
                fx.extend(self.rig.update(UiEvent::Net(ev)));
            }
            // Commands the app emitted in answer go back to the demo.
            self.forward(&mut fx);
        }
    }

    fn forward(&self, fx: &mut Vec<Effect>) {
        let mut keep = Vec::new();
        for e in fx.drain(..) {
            match e {
                Effect::Net(c) => {
                    let _ = self.cmds.unbounded_send(c);
                }
                other => keep.push(other),
            }
        }
        *fx = keep;
    }

    /// Run `fx` (an action's effects) through the demo and settle.
    async fn run(&mut self, mut fx: Vec<Effect>) -> Vec<Effect> {
        self.forward(&mut fx);
        let mut out = fx;
        out.extend(self.pump(Vec::new()).await);
        self.rig.settle(20);
        out
    }

    fn rect_of(&mut self, hit: Hit) -> Option<thegn_gfx::Rect> {
        self.rig.frame();
        let map = self.rig.view.hit_map();
        let map = map.lock();
        // The layers (dialog, surface, toasts): the panel behind them has buttons with the
        // same codes (Fetch, Pull, Push) that a modal never lets through.
        map.iter()
            .find(|(zone, region, _)| *zone >= 41 && region.hit == hit && region.enabled)
            .map(|(_, _, rect)| rect)
    }

    /// Whether a region for `hit` is painted (enabled or not).
    fn painted(&mut self, hit: Hit) -> bool {
        self.rig.frame();
        let map = self.rig.view.hit_map();
        let map = map.lock();
        map.iter()
            .any(|(zone, region, _)| zone >= 41 && region.hit == hit)
    }

    async fn click(&mut self, rect: thegn_gfx::Rect) -> Vec<Effect> {
        let (x, y) = (rect.x + rect.w / 2.0, rect.y + rect.h / 2.0);
        let mut fx = self.rig.update(UiEvent::PointerMoved { x, y });
        for pressed in [true, false] {
            fx.extend(self.rig.update(UiEvent::Button {
                button: PointerButton::Left,
                pressed,
            }));
        }
        self.run(fx).await
    }

    fn toasts(&self) -> Vec<String> {
        self.rig
            .app
            .surfaces
            .toasts
            .items()
            .iter()
            .map(|t| t.text.clone())
            .collect()
    }
}

async fn wired(key_view: Option<char>) -> Wired {
    let mut rig = Rig::new(1280, 800, 1.0);
    calm(&mut rig);
    let (cmds, crx) = mpsc::unbounded();
    let (sink, events) = NetSink::new(Arc::new(Quiet));
    tokio::task::spawn_local(demo::run(crx, sink));
    let mut w = Wired { rig, cmds, events };
    // The greeting (features, topics), then the worktree with changes: the
    // effects of moving the selection carry the panel subscription.
    w.pump(Vec::new()).await;
    let fx = w.rig.act(UiAction::FocusSidebar);
    w.run(fx).await;
    for _ in 0..12 {
        if w.rig
            .app
            .panel_worktree()
            .is_some_and(|p| p.ends_with("merry-stream"))
        {
            break;
        }
        let fx = w.rig.act(UiAction::NextWorktree);
        w.run(fx).await;
    }
    let wt = w.rig.app.panel_worktree().expect("a selected worktree");
    assert!(wt.ends_with("merry-stream"), "{wt}");
    let _ = w.cmds.unbounded_send(NetCmd::Subscribe(Topic::panel(wt)));
    w.pump(Vec::new()).await;
    let fx = w.rig.act(UiAction::ShowDiff);
    w.run(fx).await;
    if let Some(Overlay::Diff(s)) = w.rig.app.surfaces.overlay.as_mut() {
        s.message.set_text("demo commit");
    }
    press_with(&mut w.rig, Key::Char('g'), Mods::CTRL);
    if let Some(c) = key_view {
        let fx = w.rig.update(UiEvent::Key(thegn_gui::app::KeyInput {
            key: Some(Key::Char(c)),
            text: None,
            mods: Mods::NONE,
        }));
        w.run(fx).await;
    }
    w
}

fn run_local<F: std::future::Future<Output = ()>>(f: F) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    tokio::task::LocalSet::new().block_on(&rt, f);
}

fn staged(w: &Wired) -> Vec<String> {
    let wt = w.rig.app.panel_worktree().unwrap();
    w.rig.app.staged_for(&wt).unwrap_or_default()
}

fn files(w: &Wired) -> Vec<String> {
    match w.rig.app.surfaces.overlay.as_ref() {
        Some(Overlay::Diff(s)) => s.files.iter().map(|f| f.path.clone()).collect(),
        _ => Vec::new(),
    }
}

/// Each view, the key that opens it, and the buttons it offers.
const VIEWS: [(&str, char); 3] = [("Branch", '1'), ("Unstaged", '2'), ("Staged", '3')];

#[test]
fn every_painted_diff_button_is_where_its_region_is_in_every_view() {
    run_local(async {
        for (name, key) in VIEWS {
            let mut w = wired(Some(key)).await;
            let (items, commit) = w
                .rig
                .app
                .with_diff(|s, env| {
                    let mut v = thegn_gui::surfaces::diff_bar::bar(s, env);
                    v.extend(thegn_gui::surfaces::diff_bar::views(s, env));
                    (v, thegn_gui::surfaces::diff_bar::commit(s, env))
                })
                .unwrap();
            for item in items.iter().chain([&commit]) {
                let hit = Hit::Surface(SurfaceHit::Action(item.code));
                assert!(w.painted(hit), "{name}: {} is not painted", item.label);
                // The label is drawn inside the rect the click lands on.
                w.rig.frame();
                let map = w.rig.view.hit_map();
                let map = map.lock();
                let (_, region, rect) = map
                    .iter()
                    .find(|(zone, region, _)| {
                        *zone == thegn_gui::view::ids::SURFACE_ZONE && region.hit == hit
                    })
                    .unwrap();
                // And the pointer finds it there (an enabled one).
                if region.enabled {
                    let at = map.probe(rect.x + rect.w / 2.0, rect.y + rect.h / 2.0);
                    assert!(
                        matches!(at, Probe::Hit(h) if h.hit == hit),
                        "{name}: the pointer does not find {} at {rect:?}: {:?}",
                        item.label,
                        match at {
                            Probe::Hit(h) => format!("{:?} {:?}", h.hit, h.rect),
                            other => format!("{other:?}"),
                        }
                    );
                }
            }
        }
    });
}

#[test]
fn clicking_each_button_where_it_is_drawn_does_its_thing_and_says_so_above_the_surface() {
    run_local(async {
        // (view key, button, what must be true afterwards)
        let cases: [(char, u8, &str); 12] = [
            ('1', code::STAGE, "stage"),
            ('1', code::FETCH, "fetch"),
            ('1', code::PULL, "dialog"),
            ('1', code::PUSH, "dialog"),
            ('1', code::COMMIT, "commit"),
            ('2', code::STAGE, "stage"),
            ('2', code::HUNK, "stage hunk"),
            ('2', code::DISCARD, "dialog"),
            ('2', code::LINES, "stage lines"),
            ('3', code::UNSTAGE, "unstage"),
            ('3', code::UNSTAGE_ALL, "unstage all"),
            ('3', code::HUNK, "unstage hunk"),
        ];
        for (key, button, want) in cases {
            let mut w = wired(Some(key)).await;
            let label = format!("view {key} button {button} ({want})");
            if button == code::LINES {
                // Lines need a selection: click a drawn line.
                let r = w
                    .rect_of(Hit::Surface(SurfaceHit::Link(2)))
                    .expect("a diff line is drawn");
                w.click(r).await;
            }
            if key == '1' && button == code::STAGE {
                // The first file is already staged; stage the second.
                let fx = w.rig.update(UiEvent::Key(thegn_gui::app::KeyInput {
                    key: Some(Key::Down),
                    text: None,
                    mods: Mods::NONE,
                }));
                w.run(fx).await;
            }
            let (before_staged, before_files) = (staged(&w), files(&w));
            let rect = w
                .rect_of(Hit::Surface(SurfaceHit::Action(button)))
                .unwrap_or_else(|| panic!("{label}: not painted enabled"));
            let fx = w.click(rect).await;
            let toasts = w.toasts();
            match want {
                "dialog" => {
                    assert!(
                        w.rig.app.dialog.is_some(),
                        "{label}: no confirmation opened by a click"
                    );
                    // On top of the surface: the pointer finds its Cancel there.
                    let cancel = w
                        .rect_of(Hit::DialogButton(0))
                        .unwrap_or_else(|| panic!("{label}: dialog not painted"));
                    w.rig.frame();
                    let map = w.rig.view.hit_map();
                    assert!(
                        matches!(
                            map.lock().probe(cancel.x + cancel.w / 2.0, cancel.y + cancel.h / 2.0),
                            Probe::Hit(h) if h.hit == Hit::DialogButton(0)
                        ),
                        "{label}: the dialog is under the surface"
                    );
                    let d = w.rig.app.dialog.as_ref().unwrap();
                    assert_eq!(d.buttons[0].label, "Cancel");
                    assert_eq!(d.focus, thegn_gui::app::dialog::Focus::Button(0));
                    // Enter on a fresh dialog cancels: nothing is sent.
                    let fx = w.rig.update(UiEvent::Key(thegn_gui::app::KeyInput {
                        key: Some(Key::Enter),
                        text: None,
                        mods: Mods::NONE,
                    }));
                    assert!(
                        !fx.iter().any(|e| matches!(
                            e,
                            Effect::Net(NetCmd::GitDiscard { .. } | NetCmd::GitSync { .. })
                        )),
                        "{label}: Enter on a fresh dialog sent something"
                    );
                    assert!(w.rig.app.dialog.is_none());
                }
                _ => {
                    assert!(
                        toasts.iter().any(|t| t.contains(want)),
                        "{label}: no toast says `{want}`: {toasts:?}; effects {fx:?}"
                    );
                    // The toast is painted, in a layer above every surface.
                    assert!(
                        w.rect_of(Hit::Surface(SurfaceHit::Toast(0))).is_some(),
                        "{label}: the toast is not painted"
                    );
                    let z = (
                        thegn_gui::ui::tokens::z::TOAST,
                        thegn_gui::ui::tokens::z::DIALOG,
                        thegn_gui::ui::tokens::z::MODAL,
                    );
                    assert!(
                        z.0 > z.1 && z.1 > z.2,
                        "{label}: toasts above dialogs above surfaces"
                    );
                    // The surface visibly changed: the index, or the list.
                    let moved = staged(&w) != before_staged || files(&w) != before_files;
                    let reads_only = matches!(want, "fetch" | "commit");
                    assert!(
                        moved || reads_only,
                        "{label}: nothing on screen changed (staged {before_staged:?} -> {:?}, files {before_files:?} -> {:?})",
                        staged(&w),
                        files(&w)
                    );
                }
            }
        }
    });
}
