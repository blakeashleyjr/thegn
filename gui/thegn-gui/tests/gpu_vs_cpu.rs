//! The whole APP drawn twice: by the real wgpu pipelines (offscreen, e.g. on
//! lavapipe) and by the software renderer whose output the pixel goldens pin.
//! The comparison measures how far the CPU goldens can be trusted as a
//! stand-in for the GPU.
//!
//! Needs an adapter; with none each test prints a loud SKIPPED and passes
//! unless `THEGN_GFX_REQUIRE_ADAPTER=1` (what `test/gui/gpu-test.sh` sets).
//! Always printed (`--nocapture`): per state the largest channel delta, the
//! mean absolute delta and the number of pixels over 8 and over 32. Images:
//! `<repo>/target/gui-shots/gpu-vs-cpu/app_<state>_<size>.{gpu,cpu,diff}.png`.

mod common;

use std::path::PathBuf;

use common::{Rig, scenes};
use thegn_gfx::cpu::CpuFrame;
use thegn_gfx::{Gpu, OFFSCREEN_FORMAT, OffscreenTarget, Renderer};

#[allow(clippy::disallowed_macros)]
fn gpu_or_skip(test: &str) -> Option<Gpu> {
    match pollster::block_on(Gpu::headless()) {
        Ok(g) => {
            eprintln!("{test}: adapter {}", g.describe());
            Some(g)
        }
        Err(e) => {
            if std::env::var_os("THEGN_GFX_REQUIRE_ADAPTER").is_some() {
                panic!("{test}: THEGN_GFX_REQUIRE_ADAPTER is set but no adapter: {e}");
            }
            eprintln!("\n*** SKIPPED {test}: no wgpu adapter ({e}). Nothing was rendered. ***\n");
            None
        }
    }
}

/// The rig's scene through the real renderer.
fn gpu_frame(gpu: &Gpu, r: &mut Rig) -> CpuFrame {
    let size = r.size;
    let mut renderer = Renderer::new(gpu, OFFSCREEN_FORMAT, r.atlas.size());
    let target = OffscreenTarget::new(gpu, size.0, size.1);
    renderer.prepare(gpu, &mut r.scene, &mut r.atlas, size);
    let mut enc = gpu.device.create_command_encoder(&Default::default());
    renderer.render_target(&mut enc, &target, &r.scene, r.app.theme.bg0);
    gpu.queue.submit([enc.finish()]);
    CpuFrame {
        width: size.0,
        height: size.1,
        rgba: target.read_rgba(gpu),
    }
}

struct Stats {
    max: u8,
    mean: f64,
    over8: usize,
    over32: usize,
    total: usize,
}

fn compare(a: &CpuFrame, b: &CpuFrame) -> (Stats, CpuFrame) {
    assert_eq!((a.width, a.height), (b.width, b.height));
    let (mut max, mut sum, mut over8, mut over32) = (0u8, 0u64, 0usize, 0usize);
    let mut diff = Vec::with_capacity(a.rgba.len());
    for (p, q) in a.rgba.chunks_exact(4).zip(b.rgba.chunks_exact(4)) {
        let d = p
            .iter()
            .zip(q)
            .map(|(x, y)| x.abs_diff(*y))
            .max()
            .unwrap_or(0);
        max = max.max(d);
        sum += u64::from(d);
        over8 += usize::from(d > 8);
        over32 += usize::from(d > 32);
        let amp = d.saturating_mul(8);
        diff.extend_from_slice(&[amp, amp, amp, 255]);
    }
    let total = a.rgba.len() / 4;
    (
        Stats {
            max,
            mean: sum as f64 / total as f64,
            over8,
            over32,
            total,
        },
        CpuFrame {
            width: a.width,
            height: a.height,
            rgba: diff,
        },
    )
}

/// Bounds from the first lavapipe measurement; tighten as the model improves.
const MAX_MEAN: f64 = 1.0;
const MAX_OVER32: f64 = 0.002;

#[allow(clippy::disallowed_macros)]
fn check(state: &str, build: fn(&mut Rig), (w, h, s): (u32, u32, f32)) {
    let name = format!("app_{state}_{w}x{h}@{s:.2}");
    let Some(gpu) = gpu_or_skip(&name) else {
        return;
    };
    let mut r = Rig::new(w, h, s);
    build(&mut r);
    r.settle(80);
    let cpu = r.cpu();
    let gpu_img = gpu_frame(&gpu, &mut r);
    let (st, diff) = compare(&gpu_img, &cpu);
    eprintln!(
        "gpu-vs-cpu {name}: max delta {}, mean {:.3}, >8: {} ({:.3}%), >32: {} ({:.3}%)",
        st.max,
        st.mean,
        st.over8,
        100.0 * st.over8 as f64 / st.total as f64,
        st.over32,
        100.0 * st.over32 as f64 / st.total as f64
    );
    let dir = std::env::var_os("THEGN_GUI_VISUAL_ARTIFACT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(
                std::env::var("CARGO_MANIFEST_DIR")
                    .unwrap_or_else(|_| env!("CARGO_MANIFEST_DIR").to_string()),
            )
            .join("../../target/gui-shots/gpu-vs-cpu")
        });
    let required = std::env::var_os("THEGN_GUI_VISUAL_ARTIFACTS_REQUIRED").is_some();
    let mut export_errors = Vec::new();
    if let Err(error) = std::fs::create_dir_all(&dir) {
        export_errors.push(format!("could not create {}: {error}", dir.display()));
    } else {
        for (suffix, frame) in [("gpu", &gpu_img), ("cpu", &cpu), ("diff", &diff)] {
            let path = dir.join(format!("{name}.{suffix}.png"));
            match frame.to_png() {
                Ok(png) => {
                    if let Err(error) = std::fs::write(&path, png) {
                        export_errors.push(format!("could not write {}: {error}", path.display()));
                    }
                }
                Err(error) => {
                    export_errors.push(format!("could not encode {}: {error}", path.display()))
                }
            }
        }
    }
    for error in &export_errors {
        eprintln!("{error}");
    }
    if required && !export_errors.is_empty() {
        panic!(
            "required visual evidence export failed: {}",
            export_errors.join("; ")
        );
    }
    let frac = st.over32 as f64 / st.total as f64;
    assert!(
        st.mean < MAX_MEAN,
        "{name}: mean delta {:.3} (limit {MAX_MEAN}); images in {}",
        st.mean,
        dir.display()
    );
    assert!(
        frac < MAX_OVER32,
        "{name}: {:.3}% of pixels differ by more than 32 (limit {:.2}%); images in {}",
        frac * 100.0,
        MAX_OVER32 * 100.0,
        dir.display()
    );
}

const DESKTOP: (u32, u32, f32) = (1280, 800, 1.0);
const HIDPI: (u32, u32, f32) = (955, 654, 2.65);

#[test]
fn three_panes_on_the_gpu_match_the_cpu_model() {
    check("three_panes", scenes::three_panes, DESKTOP);
}

#[test]
fn the_palette_over_a_pane_matches() {
    check("palette", scenes::palette, DESKTOP);
}

#[test]
fn an_observer_fitted_at_a_fractional_scale_matches() {
    check("observer_fit", scenes::observer_fit, HIDPI);
}

#[test]
fn panel_errors_and_the_pairing_modal_match() {
    check("panel_errors", scenes::panel_errors_state, DESKTOP);
    check("pair_confirm", scenes::pair_confirm, DESKTOP);
}

#[test]
fn the_empty_state_matches() {
    check("empty", scenes::empty, HIDPI);
}
