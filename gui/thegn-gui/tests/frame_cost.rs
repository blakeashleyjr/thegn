//! What a frame costs the app itself, with no GPU and no rasteriser: the
//! event update, the damage plan, the zone rebuild into the retained scene
//! and the upload planning (what the renderer would encode). Run it in
//! release; it prints a table and asserts only shapes, never wall-clock time:
//!
//! ```sh
//! cargo test --release -p thegn-gui --features thegn-gfx/cpu --test frame_cost \
//!     -- --ignored --nocapture
//! ```
//!
//! This is the "client frame cost" of the Monitor overlay minus the parts only
//! a GPU path has (driver submission, shader compilation, swap): if this is
//! sub-millisecond and the on-screen figure is not, the difference is the GPU
//! backend, not the app.

// The table is the output.
#![allow(clippy::disallowed_macros)]

mod common;

use std::time::Instant;

use common::surface_scenes as ss;
use common::{Rig, scenes};
use thegn_gfx::upload::{UploadPlan, UploadTracker};
use thegn_gui::actions::UiAction;
use thegn_gui::app::UiEvent;
use thegn_term::input::{Key, Mods};
use thegn_ui_core::render_plan::RenderPlan;

const SIZE: (u32, u32, f32) = (1273, 871, 1.0);

/// One frame as the shell runs it, plus the upload planning a GPU shell does
/// after it. Returns the wall time in microseconds and the plan it took.
fn timed(r: &mut Rig, tracker: &mut UploadTracker, plan: &mut UploadPlan) -> (f64, RenderPlan) {
    let t = Instant::now();
    let p = r.frame();
    tracker.plan(&mut r.scene, plan);
    (t.elapsed().as_secs_f64() * 1e6, p)
}

fn report(name: &str, mut us: Vec<f64>) {
    us.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let at = |q: f64| us[((us.len() - 1) as f64 * q).round() as usize];
    println!(
        "{name:<34} n={:<5} p50 {:>9.1} us   p99 {:>9.1} us   max {:>9.1} us",
        us.len(),
        at(0.5),
        at(0.99),
        us[us.len() - 1]
    );
}

fn key(r: &mut Rig, key: Key) {
    r.update(UiEvent::Key(thegn_gui::app::KeyInput {
        key: Some(key),
        text: None,
        mods: Mods::NONE,
    }));
}

#[test]
#[ignore = "a measurement; run in release with --ignored --nocapture"]
fn frame_cost_of_the_demo_scene() {
    let mut r = Rig::new(SIZE.0, SIZE.1, SIZE.2);
    ss::calm(&mut r);
    scenes::three_panes(&mut r);
    let (mut tracker, mut plan) = (UploadTracker::default(), UploadPlan::default());
    // The very first frame: cold text cache and atlas, every zone built.
    let (first_us, first_plan) = timed(&mut r, &mut tracker, &mut plan);
    assert_ne!(first_plan, RenderPlan::Skip, "the first frame draws");
    let (second_us, _) = timed(&mut r, &mut tracker, &mut plan);
    r.settle(80);
    // Warm: the next frames shape and rasterise the rest.
    for _ in 0..20 {
        timed(&mut r, &mut tracker, &mut plan);
    }
    println!(
        "\nframe cost at {}x{}@{} (update + plan + zone rebuild + upload planning; no GPU, no rasteriser)",
        SIZE.0, SIZE.1, SIZE.2
    );

    println!(
        "{:<34} first {first_us:>9.1} us   next {second_us:>9.1} us",
        "first frame (cold)"
    );
    // An idle frame: a wake with no damage.
    let idle: Vec<f64> = (0..2000)
        .map(|_| {
            let (us, p) = timed(&mut r, &mut tracker, &mut plan);
            assert_eq!(p, RenderPlan::Skip, "nothing changed: the frame is skipped");
            us
        })
        .collect();
    report("idle frame (Skip)", idle);

    // Pane output: a build log scrolling in the observer pane.
    let pane = r.app.panes.keys().copied().min().expect("a pane");
    let mut out = Vec::new();
    for i in 0..400 {
        r.output(
            pane,
            format!("\x1b[1;32m   Compiling\x1b[0m crate-{i} v0.{i}.0\r\n").as_bytes(),
        );
        let (us, p) = timed(&mut r, &mut tracker, &mut plan);
        assert_ne!(p, RenderPlan::Skip, "output damages the pane");
        assert!(
            !matches!(p, RenderPlan::Full),
            "pane output never recomposes the chrome"
        );
        out.push(us);
    }
    report("pane-output frame (Incremental)", out);

    // A chrome frame: the pointer moving across the sidebar rows.
    let mut hover = Vec::new();
    for i in 0..400 {
        r.update(UiEvent::PointerMoved {
            x: 40.0,
            y: 90.0 + (i % 12) as f32 * 26.0,
        });
        let (us, _) = timed(&mut r, &mut tracker, &mut plan);
        hover.push(us);
    }
    report("hover frame (chrome)", hover);

    // An overlay opening and closing: the Monitor with data, then Esc.
    ss::monitor_data(&mut r);
    r.settle(80);
    let (mut open, mut shut, mut steady) = (Vec::new(), Vec::new(), Vec::new());
    for i in 0..200 {
        r.act(UiAction::OpenMonitor);
        let (us, p) = timed(&mut r, &mut tracker, &mut plan);
        assert_ne!(p, RenderPlan::Skip);
        open.push(us);
        for j in 0..2 {
            r.update(UiEvent::PointerMoved {
                x: 300.0 + (i * 3 + j) as f32,
                y: 300.0,
            });
            let (us, _) = timed(&mut r, &mut tracker, &mut plan);
            steady.push(us);
        }
        key(&mut r, Key::Escape);
        let (us, _) = timed(&mut r, &mut tracker, &mut plan);
        shut.push(us);
    }
    report("overlay open frame (Full)", open);
    report("overlay steady frame (pointer)", steady);
    report("overlay close frame", shut);
}
