//! A pure, substrate-free parser for the SGR-ANSI subset an external structural
//! differ (difftastic) emits, turning it into styled cell runs the compositor
//! can render.
//!
//! Why a bespoke parser rather than feeding difft's bytes to the terminal: the
//! diff view composes in truecolor and quantizes once at the `wire.rs`
//! chokepoint, and — crucially — **untrusted file content flows through difft**.
//! Any escape sequence this parser does not understand is *stripped*, never
//! forwarded, so a malicious file cannot smuggle cursor moves, OSC title writes,
//! or other terminal control through the diff surface. Colors are resolved to
//! RGB here (ANSI-16 and the xterm-256 cube by fixed formula, truecolor
//! verbatim) so the host maps a run to a `Tok::Rgb` seg with no color literal at
//! a draw site.
//!
//! This module is I/O-free and under the core 95% line gate; fixtures below are
//! recorded difft-shaped output.

/// A resolved 24-bit colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Rgb {
        Rgb { r, g, b }
    }
    /// `(r, g, b)` for the host's `Tok::Rgb`.
    pub fn tuple(self) -> (u8, u8, u8) {
        (self.r, self.g, self.b)
    }
}

/// The visual style of a run of cells. `None` colours mean "the surface default"
/// (the compositor's fg/bg), never a literal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellStyle {
    pub fg: Option<Rgb>,
    pub bg: Option<Rgb>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
}

/// One styled run of text (no embedded newline).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyledRun {
    pub text: String,
    pub style: CellStyle,
}

/// A rendered line: zero or more styled runs. An empty `Vec` is a blank line.
pub type StyledLine = Vec<StyledRun>;

/// Parse SGR-ANSI `input` into styled lines. Newlines split lines; carriage
/// returns and every other C0 control (and every non-SGR escape) are stripped.
pub fn parse_ansi(input: &str) -> Vec<StyledLine> {
    let mut lines: Vec<StyledLine> = Vec::new();
    let mut cur: StyledLine = Vec::new();
    let mut style = CellStyle::default();
    let mut run = String::new();

    // Flush the pending text into the current line under the *current* style.
    let flush = |run: &mut String, cur: &mut StyledLine, style: &CellStyle| {
        if !run.is_empty() {
            cur.push(StyledRun {
                text: std::mem::take(run),
                style: *style,
            });
        }
    };

    let mut params = String::new();
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => {
                // An escape: only CSI-SGR (`ESC [ … m`) changes style; everything
                // else (other CSI, OSC, 2-char escapes) is consumed and dropped.
                match chars.peek() {
                    Some('[') => {
                        chars.next();
                        let final_byte = read_csi(&mut chars, &mut params);
                        if final_byte == Some('m') {
                            flush(&mut run, &mut cur, &style);
                            apply_sgr(&params, &mut style);
                        }
                        // Non-`m` CSI (cursor moves, erases, …) is dropped.
                    }
                    Some(']') => {
                        chars.next();
                        consume_osc(&mut chars);
                    }
                    // A control char after a lone ESC (newline, another ESC, …)
                    // is not part of the escape: leave it for the main loop so a
                    // newline still splits lines and an ESC still starts a
                    // sequence.
                    Some(&c) if (c as u32) < 0x20 => {}
                    Some(_) => {
                        chars.next(); // drop the single following byte (e.g. ESC c)
                    }
                    None => {}
                }
            }
            '\u{9b}' => {
                let final_byte = read_csi(&mut chars, &mut params);
                if final_byte == Some('m') {
                    flush(&mut run, &mut cur, &style);
                    apply_sgr(&params, &mut style);
                }
            }
            '\u{9d}' => consume_osc(&mut chars),
            '\n' => {
                flush(&mut run, &mut cur, &style);
                lines.push(std::mem::take(&mut cur));
            }
            '\r' => {} // strip
            '\t' => run.push('\t'),
            // Other C0 controls, DEL and the C1 range (U+0080–U+009F, which
            // includes the single-char CSI/OSC introducers) are stripped.
            c if (c as u32) < 0x20 || ('\u{7f}'..='\u{9f}').contains(&c) => {}
            c => run.push(c),
        }
    }
    flush(&mut run, &mut cur, &style);
    if !cur.is_empty() {
        lines.push(cur);
    }
    lines
}

/// Read a CSI parameter/intermediate sequence after the `ESC [` into reused
/// `params`, returning the final byte (0x40..=0x7e). Stops at the final byte
/// (consumed) or at input end.
fn read_csi(chars: &mut std::iter::Peekable<std::str::Chars>, params: &mut String) -> Option<char> {
    params.clear();
    while let Some(&c) = chars.peek() {
        if ('\u{40}'..='\u{7e}').contains(&c) {
            chars.next();
            return Some(c);
        }
        // A control byte is not a parameter or intermediate: stop and leave it
        // for the main loop so a newline still splits lines and an ESC still
        // starts the next sequence.
        if c.is_control() {
            break;
        }
        chars.next();
        params.push(c);
    }
    None
}

/// Consume an OSC string (`ESC ] … BEL` or `… ESC \`), dropping it entirely.
fn consume_osc(chars: &mut std::iter::Peekable<std::str::Chars>) {
    while let Some(c) = chars.next() {
        if c == '\u{07}' || c == '\u{9c}' {
            return; // BEL or C1 ST terminator
        }
        if c == '\u{1b}' {
            // ST is `ESC \`; swallow the backslash if present.
            if chars.peek() == Some(&'\\') {
                chars.next();
            }
            return;
        }
    }
}

/// Apply one SGR parameter string (the part before `m`) to `style`.
fn apply_sgr(params: &str, style: &mut CellStyle) {
    // Empty params (`ESC [ m`) means reset, same as `0`.
    if params.is_empty() {
        *style = CellStyle::default();
        return;
    }
    // Each `;` group is a plain number or a colon sub-parameter group
    // (`38:2::r:g:b`, `4:3`): one self-contained attribute that must never
    // collapse to `0` (reset). A plain group that is empty means `0`; one that
    // does not parse is `None` and ignored, never a reset.
    let mut groups = params.split(';');
    while let Some(group) = groups.next() {
        if group.contains(':') {
            apply_subparams(group, style);
            continue;
        }
        match plain_param(group) {
            Some(0) => *style = CellStyle::default(),
            Some(1) => style.bold = true,
            Some(2) => style.dim = true,
            Some(3) => style.italic = true,
            Some(4) => style.underline = true,
            Some(22) => {
                style.bold = false;
                style.dim = false;
            }
            Some(23) => style.italic = false,
            Some(24) => style.underline = false,
            Some(n @ 30..=37) => style.fg = Some(ansi16((n - 30) as u8)),
            Some(39) => style.fg = None,
            Some(n @ 40..=47) => style.bg = Some(ansi16((n - 40) as u8)),
            Some(49) => style.bg = None,
            Some(n @ 90..=97) => style.fg = Some(ansi16((n - 90 + 8) as u8)),
            Some(n @ 100..=107) => style.bg = Some(ansi16((n - 100 + 8) as u8)),
            Some(n @ (38 | 48)) => {
                // The `;`-separated tail: only the plain groups that directly
                // follow belong to it. Peek on a clone so a malformed colour
                // still stops parsing the run.
                let mut tail = groups.clone();
                let (rgb, used) = match next_plain_group(&mut tail) {
                    Some(5) => {
                        let Some(index) =
                            next_plain_group(&mut tail).and_then(|n| u8::try_from(n).ok())
                        else {
                            break;
                        };
                        (xterm256(index), 2)
                    }
                    Some(2) => {
                        let (Some(r), Some(g), Some(b)) = (
                            next_plain_group(&mut tail).map(clamp8),
                            next_plain_group(&mut tail).map(clamp8),
                            next_plain_group(&mut tail).map(clamp8),
                        ) else {
                            break;
                        };
                        (Rgb::new(r, g, b), 4)
                    }
                    _ => break,
                };
                if n == 38 {
                    style.fg = Some(rgb);
                } else {
                    style.bg = Some(rgb);
                }
                for _ in 0..used {
                    groups.next();
                }
            }
            _ => {} // unknown or malformed attribute: ignore
        }
    }
}

fn plain_param(group: &str) -> Option<i64> {
    let group = group.trim();
    if group.is_empty() {
        Some(0)
    } else {
        group.parse::<i64>().ok()
    }
}

/// The next plain `;` group in an extended-colour tail, or `None` at the end,
/// at a colon sub-parameter group, or when the group does not parse.
fn next_plain_group(groups: &mut std::str::Split<'_, char>) -> Option<i64> {
    let group = groups.next()?;
    if group.contains(':') {
        return None;
    }
    plain_param(group)
}

/// Apply one colon-separated sub-parameter group (ITU T.416 style): `38:…` /
/// `48:…` colours (`2:[cs]:r:g:b` truecolor with an optional colour-space id,
/// `5:n` 256-colour) and `4:n` underline styles. Any other group (e.g. `58:…`
/// underline colour) is ignored — never treated as a reset.
fn apply_subparams(group: &str, style: &mut CellStyle) {
    let parts: Vec<i64> = group
        .split(':')
        .map(|p| p.trim().parse::<i64>().unwrap_or(0))
        .collect();
    match parts[0] {
        4 => style.underline = parts.get(1).copied().unwrap_or(1) != 0,
        38 | 48 => {
            let rgb = match parts.get(1) {
                Some(5) => parts
                    .get(2)
                    .and_then(|&n| u8::try_from(n).ok())
                    .map(xterm256),
                // `2:cs:r:g:b` (6 parts) or the common `2:r:g:b` (5 parts).
                Some(2) => {
                    let rgb = if parts.len() >= 6 {
                        &parts[3..6]
                    } else {
                        parts.get(2..5).unwrap_or(&[])
                    };
                    (rgb.len() == 3)
                        .then(|| Rgb::new(clamp8(rgb[0]), clamp8(rgb[1]), clamp8(rgb[2])))
                }
                _ => None,
            };
            if let Some(rgb) = rgb {
                if parts[0] == 38 {
                    style.fg = Some(rgb);
                } else {
                    style.bg = Some(rgb);
                }
            }
        }
        _ => {}
    }
}

fn clamp8(v: i64) -> u8 {
    v.clamp(0, 255) as u8
}

/// The standard xterm palette for the 16 ANSI colours (indices 0–15).
fn ansi16(n: u8) -> Rgb {
    const P: [(u8, u8, u8); 16] = [
        (0, 0, 0),
        (128, 0, 0),
        (0, 128, 0),
        (128, 128, 0),
        (0, 0, 128),
        (128, 0, 128),
        (0, 128, 128),
        (192, 192, 192),
        (128, 128, 128),
        (255, 0, 0),
        (0, 255, 0),
        (255, 255, 0),
        (0, 0, 255),
        (255, 0, 255),
        (0, 255, 255),
        (255, 255, 255),
    ];
    let (r, g, b) = P[(n & 0x0f) as usize];
    Rgb::new(r, g, b)
}

/// The xterm 256-colour cube → RGB (0–15 palette, 16–231 6×6×6 cube, 232–255
/// grayscale ramp) by the standard formula.
fn xterm256(n: u8) -> Rgb {
    match n {
        0..=15 => ansi16(n),
        16..=231 => {
            let n = n - 16;
            let comp = |v: u8| if v == 0 { 0 } else { 55 + 40 * v };
            Rgb::new(comp(n / 36 % 6), comp(n / 6 % 6), comp(n % 6))
        }
        _ => {
            let v = 8 + 10 * (n - 232);
            Rgb::new(v, v, v)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one_line(s: &str) -> StyledLine {
        let ls = parse_ansi(s);
        assert_eq!(ls.len(), 1, "expected one line: {ls:?}");
        ls.into_iter().next().unwrap()
    }

    #[test]
    fn plain_text_is_one_unstyled_run() {
        let line = one_line("hello world");
        assert_eq!(line.len(), 1);
        assert_eq!(line[0].text, "hello world");
        assert_eq!(line[0].style, CellStyle::default());
    }

    #[test]
    fn basic_ansi_colours_resolve_to_rgb() {
        // difft-shaped: a red-fg run, reset, then a green-fg run.
        let line = one_line("\u{1b}[31mdel\u{1b}[0m \u{1b}[32madd\u{1b}[0m");
        assert_eq!(line.len(), 3);
        assert_eq!(line[0].text, "del");
        assert_eq!(line[0].style.fg, Some(Rgb::new(128, 0, 0)));
        assert_eq!(line[1].text, " ");
        assert_eq!(line[1].style, CellStyle::default());
        assert_eq!(line[2].text, "add");
        assert_eq!(line[2].style.fg, Some(Rgb::new(0, 128, 0)));
    }

    #[test]
    fn bright_and_attributes() {
        let line = one_line("\u{1b}[1;91mBOLD\u{1b}[0m");
        assert_eq!(line[0].text, "BOLD");
        assert!(line[0].style.bold);
        assert_eq!(line[0].style.fg, Some(Rgb::new(255, 0, 0))); // bright red
    }

    #[test]
    fn truecolor_and_256() {
        let tc = one_line("\u{1b}[38;2;10;20;30mX\u{1b}[0m");
        assert_eq!(tc[0].style.fg, Some(Rgb::new(10, 20, 30)));
        // 256-colour index 196 is pure red in the cube.
        let c = one_line("\u{1b}[38;5;196mR\u{1b}[0m");
        assert_eq!(c[0].style.fg, Some(Rgb::new(255, 0, 0)));
        // Grayscale ramp entry.
        let g = one_line("\u{1b}[48;5;232mG\u{1b}[0m");
        assert_eq!(g[0].style.bg, Some(Rgb::new(8, 8, 8)));
    }

    #[test]
    fn background_and_default_reset() {
        let line = one_line("\u{1b}[41ma\u{1b}[49mb");
        assert_eq!(line[0].style.bg, Some(Rgb::new(128, 0, 0)));
        assert_eq!(line[1].style.bg, None);
    }

    #[test]
    fn newlines_split_lines_and_style_carries() {
        // difft continues a colour across a newline until reset.
        let lines = parse_ansi("\u{1b}[32ma\nb\u{1b}[0m\nc");
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0][0].text, "a");
        assert_eq!(lines[0][0].style.fg, Some(Rgb::new(0, 128, 0)));
        // Style carries onto the next line's run.
        assert_eq!(lines[1][0].text, "b");
        assert_eq!(lines[1][0].style.fg, Some(Rgb::new(0, 128, 0)));
        // Reset then plain.
        assert_eq!(lines[2][0].text, "c");
        assert_eq!(lines[2][0].style, CellStyle::default());
    }

    #[test]
    fn blank_line_between_content() {
        let lines = parse_ansi("a\n\nb");
        assert_eq!(lines.len(), 3);
        assert!(lines[1].is_empty(), "middle line is blank");
    }

    #[test]
    fn unknown_escapes_are_stripped_never_forwarded() {
        // A cursor move, an erase, an OSC title write, and a bare 2-char escape:
        // all consumed, none surface as text or style.
        let evil = "\u{1b}[2J\u{1b}[10;5Hmove\u{1b}]0;pwned\u{07}safe\u{1b}c";
        let line = one_line(evil);
        assert_eq!(line.len(), 1);
        assert_eq!(line[0].text, "movesafe");
        assert_eq!(line[0].style, CellStyle::default());
    }

    #[test]
    fn c0_controls_are_dropped_but_tab_kept() {
        let line = one_line("a\u{0007}\r\tb");
        assert_eq!(line[0].text, "a\tb");
    }

    #[test]
    fn c1_controls_and_del_are_stripped() {
        let line = one_line("a\u{1b}[2Jb\u{9b}2Jc\u{9d}0;x\u{9c}d\u{7f}");
        assert_eq!(line[0].text, "abcd");

        // C1 ST terminates both seven-bit and C1 OSC introducers without
        // consuming the visible text that follows.
        let line = one_line("a\u{1b}]0;x\u{9c}b");
        assert_eq!(line[0].text, "ab");
    }

    #[test]
    fn out_of_range_256_index_is_not_truncated() {
        // 300 as u8 would wrap to 44; it must be treated as malformed instead.
        let line = one_line("\u{1b}[38;5;300mx");
        assert_eq!(line[0].style.fg, None);

        let line = one_line("\u{1b}[31mred\u{1b}[38;5;9223372036854775808mstill red");
        assert_eq!(line[1].style.fg, Some(Rgb::new(128, 0, 0)));
        assert_eq!(line[1].text, "still red");
    }

    #[test]
    fn malformed_sgr_does_not_panic() {
        // Truncated extended colour, stray semicolons, non-numeric params.
        let _ = parse_ansi("\u{1b}[38;2;10mx"); // best-effort: test smoke: this path must not panic
        let _ = parse_ansi("\u{1b}[;;mx"); // best-effort: test smoke: this path must not panic
        let _ = parse_ansi("\u{1b}[38;5mx"); // best-effort: test smoke: this path must not panic
        let _ = parse_ansi("\u{1b}[99mx"); // best-effort: test smoke: this path must not panic
        // Empty SGR resets.
        let line = one_line("\u{1b}[31mred\u{1b}[mplain");
        assert_eq!(line[1].style, CellStyle::default());

        // An omitted SGR attribute still means reset, even alongside a valid
        // following attribute.
        let line = one_line("\u{1b}[1;31mbold red\u{1b}[;32mplain green");
        assert!(!line[1].style.bold);
        assert_eq!(line[1].style.fg, Some(Rgb::new(0, 128, 0)));
    }

    #[test]
    fn colon_subparam_truecolor_sets_colour_instead_of_resetting() {
        // ITU T.416 form with an (empty) colour-space id, and without one.
        let line = one_line("\u{1b}[1m\u{1b}[38:2::10:20:30mX");
        assert_eq!(line[0].style.fg, Some(Rgb::new(10, 20, 30)));
        assert!(line[0].style.bold, "a colon param must not reset the style");
        let line = one_line("\u{1b}[48:2:1:2:3mX");
        assert_eq!(line[0].style.bg, Some(Rgb::new(1, 2, 3)));
        let line = one_line("\u{1b}[38:5:196mX");
        assert_eq!(line[0].style.fg, Some(Rgb::new(255, 0, 0)));
    }

    #[test]
    fn colon_underline_style_does_not_reset() {
        // `4:3` (curly underline) underlines and keeps the existing colour.
        let line = one_line("\u{1b}[31;4:3mX");
        assert!(line[0].style.underline);
        assert_eq!(line[0].style.fg, Some(Rgb::new(128, 0, 0)));
        // `4:0` turns underline off.
        let line = one_line("\u{1b}[4m\u{1b}[4:0mX");
        assert!(!line[0].style.underline);
        // An unknown colon group (underline colour) is ignored, not a reset.
        let line = one_line("\u{1b}[1;58:2::1:2:3mX");
        assert!(line[0].style.bold);
    }

    #[test]
    fn control_inside_malformed_csi_does_not_swallow_the_next_line() {
        let lines = parse_ansi("a\u{1b}[31\nb");
        assert_eq!(lines.len(), 2, "newline must split: {lines:?}");
        assert_eq!(lines[0][0].text, "a");
        assert_eq!(lines[1][0].text, "b");
        // An ESC inside a broken CSI starts a fresh sequence instead of being eaten.
        let line = one_line("a\u{1b}[31\u{1b}[32mB");
        assert_eq!(line.len(), 2);
        assert_eq!(line[0].text, "a");
        assert_eq!(line[1].text, "B");
        assert_eq!(line[1].style.fg, Some(Rgb::new(0, 128, 0)));
    }

    #[test]
    fn esc_before_newline_keeps_the_newline() {
        let lines = parse_ansi("a\u{1b}\nb");
        assert_eq!(lines.len(), 2, "lines must not merge: {lines:?}");
        assert_eq!(lines[0][0].text, "a");
        assert_eq!(lines[1][0].text, "b");
        // ESC ESC [ 31 m: the second ESC still starts an SGR.
        let line = one_line("\u{1b}\u{1b}[31mR");
        assert_eq!(line[0].style.fg, Some(Rgb::new(128, 0, 0)));
        assert_eq!(line[0].text, "R");
    }

    #[test]
    fn recorded_difft_snippet_parses() {
        // A compact recording of the shape difft emits for a one-line change:
        // a magenta file header, a green added token, a red removed token.
        let recorded = concat!(
            "\u{1b}[1;35msrc/lib.rs\u{1b}[0m\n",
            "\u{1b}[38;5;40m1 fn add(a: i32) -> i32 {\u{1b}[0m\n",
            "\u{1b}[38;5;160m1 fn add(a: i64) -> i64 {\u{1b}[0m\n",
        );
        let lines = parse_ansi(recorded);
        assert_eq!(lines.len(), 3);
        assert!(lines[0][0].style.bold);
        assert_eq!(lines[0][0].text, "src/lib.rs");
        assert!(lines[1][0].style.fg.is_some());
        assert!(lines[2][0].text.contains("i64"));
    }
}
