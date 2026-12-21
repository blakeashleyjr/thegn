//! `screenshot`: render the showcase scenes to PNG with the software
//! renderer — no GPU, no window. For the README and bug reports.
//!
//! `cargo run -p thegn-gfx --features cpu --example screenshot -- [out_dir] [scale]`
//! writes `demo.png`, `terminal.png` and `layers.png` (default `.` and 2.0).

use thegn_gfx::cpu::CpuRenderer;
use thegn_gfx::sample::{demo_showcase, layers_showcase, terminal_showcase};

fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let dir = args.next().unwrap_or_else(|| ".".into());
    let scale: f32 = args.next().and_then(|s| s.parse().ok()).unwrap_or(2.0);
    for (name, s) in [
        ("demo", demo_showcase(scale)),
        ("terminal", terminal_showcase(scale)),
        ("layers", layers_showcase(scale)),
    ] {
        let frame = CpuRenderer::new().render(&s.scene, &s.atlas, s.clear, s.size);
        let path = format!("{dir}/{name}.png");
        std::fs::write(&path, frame.to_png()?).map_err(|e| format!("{path}: {e}"))?;
        log_line(&path, frame.width, frame.height);
    }
    Ok(())
}

// The report is this tool's output (the root clippy.toml bans bare print macros
// for the thegn binary's stdout contract).
#[allow(clippy::disallowed_macros)]
fn log_line(path: &str, w: u32, h: u32) {
    println!("wrote {path} ({w}x{h})");
}
