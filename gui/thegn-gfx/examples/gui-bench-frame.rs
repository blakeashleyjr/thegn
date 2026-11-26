//! `gui-bench-frame`: CPU cost of a 200×50 full-damage grid frame and of a
//! single-dirty-row frame (rebuild + upload planning + encode). Machine
//! dependent — advisory, like the root `just bench*` recipes; the work-shape
//! assertions live in the tests.
//!
//! `cargo run --release -p thegn-gfx --example gui-bench-frame`
//! Without a GPU adapter it measures the CPU-only part (list rebuild) and
//! says so.

use std::time::{Duration, Instant};

use thegn_gfx::sample::{BG, SampleGrid};
use thegn_gfx::{
    CosmicText, GlyphAtlas, Gpu, GridRenderer, ListId, OFFSCREEN_FORMAT, OffscreenTarget, Renderer,
    RowDamage, Scene,
};

const ITERS: usize = 200;

fn pct(v: &mut [Duration], q: f64) -> Duration {
    v.sort_unstable();
    v[((v.len() - 1) as f64 * q).round() as usize]
}

// The report on stdout IS this tool's output (the root clippy.toml bans
// bare print macros for the thegn binary's stdout contract).
#[allow(clippy::disallowed_macros)]
fn main() {
    let mut text = CosmicText::new();
    let mut atlas = GlyphAtlas::default();
    let mut scene = Scene::new();
    let mut grid = SampleGrid::demo(50, 200);
    let mut gr = GridRenderer::new(&mut text, 14.0, BG);
    let (cw, ch) = gr.cell_size();
    let size = ((cw * 200.0) as u32, (ch * 50.0) as u32);
    let gpu = pollster::block_on(Gpu::headless()).ok();
    let mut gpu_parts = gpu.as_ref().map(|g| {
        (
            Renderer::new(g, OFFSCREEN_FORMAT, atlas.size()),
            OffscreenTarget::new(g, size.0, size.1),
        )
    });
    match &gpu {
        Some(g) => println!("adapter: {}", g.describe()),
        None => println!("adapter: NONE — measuring CPU list rebuild only"),
    }
    // Warm the glyph cache once (first-frame shaping is not a steady-state cost).
    gr.update(
        &grid,
        RowDamage::All,
        &mut text,
        &mut atlas,
        scene.list_mut(ListId::Pane(0)),
    );

    let mut run = |label: &str, full: bool| {
        let mut times = Vec::with_capacity(ITERS);
        let mut bytes = 0;
        for i in 0..ITERS {
            // Change content so the rebuild is real work, not a no-op compare.
            let row = (i % 50) as u16;
            let word = if i % 2 == 0 { "abc" } else { "xyz" };
            if full {
                // Full damage: every row's content changes, so every row is rebuilt.
                for r in 0..50 {
                    grid.write(r, 0, word, Default::default());
                }
            } else {
                grid.write(row, 0, word, Default::default());
            }
            let t = Instant::now();
            let rows = [row];
            let damage = if full {
                RowDamage::All
            } else {
                RowDamage::Rows(&rows)
            };
            gr.update(
                &grid,
                damage,
                &mut text,
                &mut atlas,
                scene.list_mut(ListId::Pane(0)),
            );
            if let (Some(g), Some((r, target))) = (&gpu, &mut gpu_parts) {
                let p = r.prepare(g, &mut scene, &mut atlas, size);
                bytes = p.instance_bytes;
                let mut enc = g.device.create_command_encoder(&Default::default());
                r.render_target(&mut enc, &*target, &scene, BG);
                let cb = enc.finish();
                times.push(t.elapsed());
                g.queue.submit([cb]);
                // best-effort: keep the queue from growing unboundedly.
                let _ = g
                    .device
                    .poll(thegn_gfx::wgpu::PollType::wait_indefinitely());
            } else {
                times.push(t.elapsed());
            }
        }
        println!(
            "{label:<28} p50 {:>8.1?}  p99 {:>8.1?}  last upload {bytes} B",
            pct(&mut times, 0.5),
            pct(&mut times, 0.99)
        );
    };
    run("200x50 full damage", true);
    run("200x50 single dirty row", false);
}
