//! Terminal QR rendering for one-time invitations (`thegn pair direct new --qr`).
//!
//! The renderer is pure text: Unicode half blocks, two module rows per line,
//! a four-module quiet zone on every side, error-correction level M. Light
//! modules are drawn as lit glyphs, so the code reads correctly on a dark
//! background; the caller adds colour (white on black) only when stdout is a
//! terminal, which keeps this output stable for snapshots.

use anyhow::{Context, Result};
use qrcode::{Color, EcLevel, QrCode};

/// Light modules padded around the symbol on every side (the QR spec minimum).
pub(crate) const QUIET_ZONE: usize = 4;

/// Render `payload` as half-block text. Every line is exactly
/// `width + 2 * QUIET_ZONE` characters followed by `\n`.
pub(crate) fn render(payload: &str) -> Result<String> {
    let code = QrCode::with_error_correction_level(payload.as_bytes(), EcLevel::M)
        .context("encode QR code")?;
    let width = code.width();
    let colors = code.to_colors();
    let side = width + 2 * QUIET_ZONE;
    let light = |row: usize, col: usize| -> bool {
        if row < QUIET_ZONE || col < QUIET_ZONE {
            return true;
        }
        let (r, c) = (row - QUIET_ZONE, col - QUIET_ZONE);
        if r >= width || c >= width {
            return true;
        }
        colors[r * width + c] == Color::Light
    };
    let mut out = String::with_capacity((side * 3 + 1) * side.div_ceil(2));
    for top in (0..side).step_by(2) {
        for col in 0..side {
            // A final odd row pairs with a light filler row below it.
            let glyph = match (light(top, col), top + 1 >= side || light(top + 1, col)) {
                (true, true) => '█',
                (true, false) => '▀',
                (false, true) => '▄',
                (false, false) => ' ',
            };
            out.push(glyph);
        }
        out.push('\n');
    }
    Ok(out)
}

/// Render `payload`, or refuse (returning no partial output) when the code is
/// wider than `columns`.
pub(crate) fn render_for_width(payload: &str, columns: usize) -> Result<String> {
    let block = render(payload)?;
    let side = block.lines().next().map_or(0, |line| line.chars().count());
    anyhow::ensure!(
        side <= columns,
        "QR code needs {side} columns but the terminal has {columns}; widen the terminal, or use --out without --qr"
    );
    Ok(block)
}

/// Width of the terminal on stdout: the window size, else `COLUMNS`, else 80.
pub(crate) fn terminal_columns() -> usize {
    crate::platform::stdout_columns()
        .or_else(|| std::env::var("COLUMNS").ok()?.trim().parse().ok())
        .filter(|columns| *columns > 0)
        .unwrap_or(80)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `render("thegn")`: version 1 (21 modules) + 8 quiet = 29 columns, 15 lines.
    const EXPECTED: &str = "\
█████████████████████████████
█████████████████████████████
████ ▄▄▄▄▄ █▄▀▄█▀█ ▄▄▄▄▄ ████
████ █   █ █▀▀ ▄▀█ █   █ ████
████ █▄▄▄█ █ █ ▀▄█ █▄▄▄█ ████
████▄▄▄▄▄▄▄█ █ ▀ █▄▄▄▄▄▄▄████
████▄███ █▄▄ █▄ ▀▄▄ ▄▄█▀▄████
████▄▄▄▄ █▄▄█▄▄▄█▀ ▄ ▄█▄█████
████▄█▄█▄▄▄▄▀█▄█   ██▀▀█▄████
████ ▄▄▄▄▄ █▄▄▀▀ ▄█▀███ █████
████ █   █ █▄█▄ ▀█▄▄▄▀▀▀ ████
████ █▄▄▄█ ██▀▄▄█▀  ▄█▄██████
████▄▄▄▄▄▄▄█▄█▄█▄▄▄▄▄███▄████
█████████████████████████████
█████████████████████████████
";

    #[test]
    fn renders_known_payload_to_expected_module_matrix() {
        let block = render("thegn").unwrap();
        assert_eq!(block, EXPECTED, "\n{block}");
        assert_eq!(block.lines().count(), 15);
        assert!(block.lines().all(|line| line.chars().count() == 29));
    }

    #[test]
    fn includes_four_module_quiet_zone() {
        let block = render("thegn").unwrap();
        let lines: Vec<&str> = block.lines().collect();
        let all_light = |line: &str| line.chars().all(|c| c == '█');
        // Four light pad rows fold into the first two lines; 29 rows leave the
        // last line as the final pad row plus the light filler row, the line
        // above it as two pad rows, and the third-last line's lower half light.
        assert!(all_light(lines[0]) && all_light(lines[1]));
        assert!(all_light(lines[lines.len() - 2]));
        assert!(all_light(lines[lines.len() - 1]));
        assert!(
            lines[lines.len() - 3]
                .chars()
                .all(|c| matches!(c, '█' | '▄')),
            "{}",
            lines[lines.len() - 3]
        );
        for line in &lines {
            let chars: Vec<char> = line.chars().collect();
            assert!(chars[..QUIET_ZONE].iter().all(|c| *c == '█'), "{line}");
            assert!(
                chars[chars.len() - QUIET_ZONE..].iter().all(|c| *c == '█'),
                "{line}"
            );
        }
        // The symbol itself starts right after the pad: line 2 holds module
        // rows 4-5, whose first module is the dark finder corner.
        assert_ne!(lines[2].chars().nth(QUIET_ZONE), Some('█'));
    }

    #[test]
    fn refuses_when_wider_than_terminal() {
        let error = render_for_width("thegn", 28).unwrap_err().to_string();
        assert!(error.contains("29 columns"), "{error}");
        assert!(error.contains("28"), "{error}");
        assert!(render_for_width("thegn", 29).is_ok());
    }
}
