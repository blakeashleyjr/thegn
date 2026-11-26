//! Compare the renderer's own showcase scenes on the CPU and a real GPU.

#![cfg(feature = "cpu")]
// The skip note and per-scene deltas go to stderr for the developer reading the run.
#![allow(clippy::disallowed_macros)]

use std::path::PathBuf;

use thegn_gfx::cpu::{CpuFrame, CpuRenderer};
use thegn_gfx::sample::{Showcase, demo_showcase, layers_showcase, terminal_showcase};
use thegn_gfx::{Gpu, OFFSCREEN_FORMAT, OffscreenTarget, Renderer};

#[test]
fn renderer_showcases_match_the_cpu_model() {
    let gpu = match pollster::block_on(Gpu::headless()) {
        Ok(gpu) => gpu,
        Err(error) if std::env::var_os("THEGN_GFX_REQUIRE_ADAPTER").is_none() => {
            eprintln!("SKIPPED renderer comparison: no GPU adapter ({error})");
            return;
        }
        Err(error) => panic!("renderer comparison requires a GPU adapter: {error}"),
    };
    eprintln!("renderer comparison: {}", gpu.describe());
    for (name, scene) in [
        ("demo_scene", demo_showcase(1.0)),
        ("layers", layers_showcase(1.0)),
        ("terminal_features", terminal_showcase(1.5)),
    ] {
        compare(&gpu, name, scene);
    }
}

fn compare(gpu: &Gpu, name: &str, mut demo: Showcase) {
    let expected = CpuRenderer::new().render(&demo.scene, &demo.atlas, demo.clear, demo.size);
    let target = OffscreenTarget::new(gpu, demo.size.0, demo.size.1);
    let mut renderer = Renderer::new(gpu, OFFSCREEN_FORMAT, demo.atlas.size());
    renderer.prepare(gpu, &mut demo.scene, &mut demo.atlas, demo.size);
    let mut encoder = gpu.device.create_command_encoder(&Default::default());
    renderer.render_target(&mut encoder, &target, &demo.scene, demo.clear);
    gpu.queue.submit([encoder.finish()]);
    let actual = CpuFrame {
        width: demo.size.0,
        height: demo.size.1,
        rgba: target.read_rgba(gpu),
    };

    let (max, large) = expected.diff(&actual, 32).expect("same frame dimensions");
    let pixels = expected.rgba.len() / 4;
    let mean = expected
        .rgba
        .iter()
        .zip(&actual.rgba)
        .map(|(a, b)| u64::from(a.abs_diff(*b)))
        .sum::<u64>() as f64
        / expected.rgba.len() as f64;
    eprintln!("{name}: max delta {max}, mean {mean:.3}, {large} large differences");
    // Preserve AA tolerance while catching both widespread color drift and
    // concentrated missing glyphs or geometry.
    if mean >= 1.0 || large > pixels / 500 {
        let diff = expected
            .difference_image(&actual)
            .expect("same frame dimensions");
        let directory = std::env::var_os("THEGN_GFX_VISUAL_ARTIFACT_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(
                    std::env::var("CARGO_MANIFEST_DIR")
                        .unwrap_or_else(|_| env!("CARGO_MANIFEST_DIR").to_owned()),
                )
                .join("tests/golden")
            });
        let actual_path = directory.join(format!("{name}.gpu.actual.png"));
        let diff_path = directory.join(format!("{name}.gpu.diff.png"));
        std::fs::write(&actual_path, actual.to_png().expect("encode GPU frame"))
            .expect("required visual evidence export failed: write GPU frame");
        std::fs::write(
            &diff_path,
            diff.to_png()
                .expect("required visual evidence export failed: encode GPU diff"),
        )
        .expect("required visual evidence export failed: write GPU diff");
        panic!(
            "{name}: mean delta {mean:.3}, {large} large differences of {pixels} pixels; actual: {}; diff: {}",
            actual_path.display(),
            diff_path.display()
        );
    }
}
