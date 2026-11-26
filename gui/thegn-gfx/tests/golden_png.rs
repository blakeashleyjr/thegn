//! Golden-image tests through the software renderer (`cpu` feature): real
//! pixels with no GPU, no Vulkan loader.
//!
//! Goldens live in `tests/golden/*.png`. Re-record after an intended change
//! with `THEGN_GFX_UPDATE_GOLDEN=1 cargo test -p thegn-gfx --features cpu
//! --test golden_png` and **look at the diff** (the PNGs are the point: open
//! them). A mismatch writes `<name>.actual.png` and a same-size `<name>.diff.png`
//! next to the golden when the baseline can be compared.
//!
//! The comparison tolerates ±[`TOLERANCE`] per channel on at most
//! [`MAX_OFF_PIXELS`] pixels, so a libm `pow`/`sin` last-ulp difference on
//! another machine does not fail the test while a missing glyph, a gap in a
//! box line or a changed colour does.

#![cfg(feature = "cpu")]

use std::path::PathBuf;
use thegn_gfx::cpu::{CpuFrame, CpuRenderer};
use thegn_gfx::sample::{Showcase, demo_showcase, layers_showcase, terminal_showcase};

const TOLERANCE: u8 = 3;
const MAX_OFF_PIXELS: usize = 40;

fn render(s: &Showcase) -> CpuFrame {
    CpuRenderer::new().render(&s.scene, &s.atlas, s.clear, s.size)
}

fn check(name: &str, actual: &CpuFrame) {
    // Read at run time (a shared target dir can hand this binary to another checkout).
    let dir = format!(
        "{}/tests/golden",
        std::env::var("CARGO_MANIFEST_DIR")
            .unwrap_or_else(|_| env!("CARGO_MANIFEST_DIR").to_string())
    );
    let path = format!("{dir}/{name}.png");
    let png = actual.to_png().expect("encode");
    if std::env::var_os("THEGN_GFX_UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, png).expect("write golden");
        return;
    }
    let artifact_dir = std::env::var_os("THEGN_GFX_GOLDEN_ARTIFACT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(&dir));
    let actual_path = artifact_dir.join(format!("{name}.actual.png"));
    let save_actual = || {
        std::fs::create_dir_all(&artifact_dir)
            .expect("required visual evidence export failed: create mismatch artifact dir");
        std::fs::write(&actual_path, &png)
            .expect("required visual evidence export failed: write actual");
    };
    let bytes = std::fs::read(&path).unwrap_or_else(|e| {
        save_actual();
        panic!(
            "{path}: {e} (record it with THEGN_GFX_UPDATE_GOLDEN=1); wrote {}",
            actual_path.display()
        );
    });
    let golden = CpuFrame::from_png(&bytes).unwrap_or_else(|e| {
        save_actual();
        panic!("{path}: {e}; wrote {}", actual_path.display());
    });
    let Some((max, over)) = actual.diff(&golden, TOLERANCE) else {
        save_actual();
        panic!(
            "{name}: size {}x{} but the golden is {}x{}; wrote {}",
            actual.width,
            actual.height,
            golden.width,
            golden.height,
            actual_path.display()
        );
    };
    if over > MAX_OFF_PIXELS {
        save_actual();
        let diff_path = artifact_dir.join(format!("{name}.diff.png"));
        let diff = actual
            .difference_image(&golden)
            .expect("same frame dimensions");
        std::fs::create_dir_all(&artifact_dir)
            .expect("required visual evidence export failed: create mismatch artifact dir");
        std::fs::write(
            &diff_path,
            diff.to_png()
                .expect("required visual evidence export failed: encode diff"),
        )
        .expect("required visual evidence export failed: write diff");
        panic!(
            "{name}: {over} pixels differ by more than {TOLERANCE} (max {max}); actual: {}; diff: {}",
            actual_path.display(),
            diff_path.display()
        );
    }
}

#[test]
fn demo_scene_looks_like_its_golden() {
    let s = demo_showcase(1.0);
    let f = render(&s);
    assert_eq!((f.width, f.height), s.size);
    check("demo_scene", &f);
}

#[test]
fn terminal_features_look_like_their_golden() {
    check("terminal_features", &render(&terminal_showcase(1.5)));
}

#[test]
fn layered_overlays_look_like_their_golden() {
    check("layers", &render(&layers_showcase(1.0)));
}

#[test]
fn hidpi_fractional_scale_keeps_box_lines_gap_free() {
    // At the scale the browser test runs (2.65) the cells have fractional font
    // metrics; every box-drawing cell must still tile. The top border
    // `┌──────┬──────┐` is 15 cells: between the first and last cell centres some
    // pixel row is solid line colour all the way across, with no seam.
    let s = terminal_showcase(2.65);
    let f = render(&s);
    let pad = (8.0f32 * 2.65).round() as u32;
    let cw = (s.size.0 - 2 * pad) / 46;
    let (x0, x1) = (pad + cw, pad + 14 * cw);
    let solid_rows = (pad..pad + cw * 2)
        .filter(|&y| (x0..x1).all(|x| f.pixel(x, y)[2] > 150 && f.pixel(x, y)[0] < 180))
        .count();
    assert!(
        solid_rows >= 2,
        "no gap-free horizontal line across 13 cells at 2.65x (cw={cw})"
    );
    // The vertical bars of `│ cell │ cell │` are likewise continuous down two rows.
}

#[test]
fn scenes_render_deterministically() {
    let a = render(&terminal_showcase(1.0));
    let b = render(&terminal_showcase(1.0));
    assert_eq!(a, b);
}
