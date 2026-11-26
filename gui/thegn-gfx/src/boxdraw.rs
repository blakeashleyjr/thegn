//! Procedural glyphs that must tile exactly, cell to cell, at any cell size:
//! box drawing (U+2500–257F), block elements and shades (U+2580–259F),
//! braille (U+2800–28FF), sextants (U+1FB00–1FB3B) and the Powerline
//! symbols (U+E0A0–E0A2, U+E0B0–E0B7).
//!
//! A font cannot promise any of that: its lines are placed in em units and
//! hinted per size, so neighbouring cells show gaps or double-thick joins.
//! Here every glyph is rasterised into a coverage mask of **exactly** the
//! cell's pixel size (`cw × ch`); the grid puts it in the atlas keyed by
//! `(codepoint, cw, ch)` and draws it at the cell origin. Straight segments
//! are whole-pixel rectangles derived from `(cw, ch)` alone, so the arm that
//! leaves one cell lands on the pixels the next cell's arm starts on;
//! curves, diagonals and triangles are anti-aliased by 4×4 supersampling.
//!
//! Pure functions, no GPU: the tests assert the tiling properties directly.

/// A coverage mask, one byte per pixel, rows tightly packed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mask {
    /// Width in pixels (the cell width).
    pub w: u32,
    /// Height in pixels (the cell height).
    pub h: u32,
    /// `w * h` coverage bytes.
    pub data: Vec<u8>,
}

impl Mask {
    fn new(w: u32, h: u32) -> Self {
        Self {
            w,
            h,
            data: vec![0; (w * h) as usize],
        }
    }

    /// Coverage at `(x, y)`.
    pub fn at(&self, x: u32, y: u32) -> u8 {
        self.data[(y * self.w + x) as usize]
    }

    /// Fill `x0..x1 × y0..y1` (clipped to the mask) with full coverage.
    fn rect(&mut self, x0: i32, y0: i32, x1: i32, y1: i32) {
        let (x0, x1) = (x0.clamp(0, self.w as i32), x1.clamp(0, self.w as i32));
        let (y0, y1) = (y0.clamp(0, self.h as i32), y1.clamp(0, self.h as i32));
        for y in y0..y1 {
            for x in x0..x1 {
                self.data[(y as u32 * self.w + x as u32) as usize] = 255;
            }
        }
    }

    /// Add anti-aliased coverage of the shape `inside(x, y)` (pixel-space
    /// coordinates), by `SS × SS` supersampling; keeps the larger coverage.
    fn shape(&mut self, inside: impl Fn(f32, f32) -> bool) {
        const SS: u32 = 4;
        for y in 0..self.h {
            for x in 0..self.w {
                let mut n = 0;
                for sy in 0..SS {
                    for sx in 0..SS {
                        let px = x as f32 + (sx as f32 + 0.5) / SS as f32;
                        let py = y as f32 + (sy as f32 + 0.5) / SS as f32;
                        n += u32::from(inside(px, py));
                    }
                }
                let v = ((n * 255 + SS * SS / 2) / (SS * SS)) as u8;
                let o = (y * self.w + x) as usize;
                self.data[o] = self.data[o].max(v);
            }
        }
    }

    fn fill(&mut self, v: u8) {
        self.data.iter_mut().for_each(|b| *b = v);
    }
}

/// True when `c` is drawn procedurally.
pub fn is_procedural(c: char) -> bool {
    matches!(
        c as u32,
        0x2500..=0x259F | 0x2800..=0x28FF | 0x1FB00..=0x1FB3B | 0xE0A0..=0xE0A2 | 0xE0B0..=0xE0B7
    )
}

/// The light line thickness for a cell, in whole pixels.
pub fn light_thickness(cw: u32, ch: u32) -> u32 {
    let t = (ch as f32 / 14.0).round() as u32;
    t.clamp(1, (cw.min(ch) / 3).max(1))
}

/// Heavy line thickness for a light thickness `t`.
fn heavy_thickness(t: u32) -> u32 {
    if t <= 1 { 3 } else { t * 2 }
}

/// Rasterise `c` into a `cw × ch` mask; `None` when `c` is not procedural
/// or the cell is degenerate.
pub fn rasterize(c: char, cw: u32, ch: u32) -> Option<Mask> {
    if !is_procedural(c) || cw == 0 || ch == 0 {
        return None;
    }
    let mut m = Mask::new(cw, ch);
    let cp = c as u32;
    match cp {
        0x2500..=0x257F => box_drawing(&mut m, cp),
        0x2580..=0x259F => block_element(&mut m, cp),
        0x2800..=0x28FF => braille(&mut m, cp - 0x2800),
        0x1FB00..=0x1FB3B => sextant(&mut m, cp - 0x1FB00),
        _ => powerline(&mut m, cp),
    }
    Some(m)
}

// ---- box drawing ------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum S {
    N,
    L,
    H,
    D,
}

/// `(left, right, up, down)` arm styles for U+2500..=U+257F, from the
/// Unicode names (e.g. U+2521 "down light and right up heavy").
fn arms(cp: u32) -> Option<[S; 4]> {
    use S::{D, H, L, N};
    let a = match cp {
        0x2500 => [L, L, N, N],
        0x2501 => [H, H, N, N],
        0x2502 => [N, N, L, L],
        0x2503 => [N, N, H, H],
        // 250C..=254B: corners, tees and crosses, light/heavy.
        0x250C => [N, L, N, L],
        0x250D => [N, H, N, L],
        0x250E => [N, L, N, H],
        0x250F => [N, H, N, H],
        0x2510 => [L, N, N, L],
        0x2511 => [H, N, N, L],
        0x2512 => [L, N, N, H],
        0x2513 => [H, N, N, H],
        0x2514 => [N, L, L, N],
        0x2515 => [N, H, L, N],
        0x2516 => [N, L, H, N],
        0x2517 => [N, H, H, N],
        0x2518 => [L, N, L, N],
        0x2519 => [H, N, L, N],
        0x251A => [L, N, H, N],
        0x251B => [H, N, H, N],
        0x251C => [N, L, L, L],
        0x251D => [N, H, L, L],
        0x251E => [N, L, H, L],
        0x251F => [N, L, L, H],
        0x2520 => [N, L, H, H],
        0x2521 => [N, H, H, L],
        0x2522 => [N, H, L, H],
        0x2523 => [N, H, H, H],
        0x2524 => [L, N, L, L],
        0x2525 => [H, N, L, L],
        0x2526 => [L, N, H, L],
        0x2527 => [L, N, L, H],
        0x2528 => [L, N, H, H],
        0x2529 => [H, N, H, L],
        0x252A => [H, N, L, H],
        0x252B => [H, N, H, H],
        0x252C => [L, L, N, L],
        0x252D => [H, L, N, L],
        0x252E => [L, H, N, L],
        0x252F => [H, H, N, L],
        0x2530 => [L, L, N, H],
        0x2531 => [H, L, N, H],
        0x2532 => [L, H, N, H],
        0x2533 => [H, H, N, H],
        0x2534 => [L, L, L, N],
        0x2535 => [H, L, L, N],
        0x2536 => [L, H, L, N],
        0x2537 => [H, H, L, N],
        0x2538 => [L, L, H, N],
        0x2539 => [H, L, H, N],
        0x253A => [L, H, H, N],
        0x253B => [H, H, H, N],
        0x253C => [L, L, L, L],
        0x253D => [H, L, L, L],
        0x253E => [L, H, L, L],
        0x253F => [H, H, L, L],
        0x2540 => [L, L, H, L],
        0x2541 => [L, L, L, H],
        0x2542 => [L, L, H, H],
        0x2543 => [H, L, H, L],
        0x2544 => [L, H, H, L],
        0x2545 => [H, L, L, H],
        0x2546 => [L, H, L, H],
        0x2547 => [H, H, H, L],
        0x2548 => [H, H, L, H],
        0x2549 => [H, L, H, H],
        0x254A => [L, H, H, H],
        0x254B => [H, H, H, H],
        // Double lines.
        0x2550 => [D, D, N, N],
        0x2551 => [N, N, D, D],
        0x2552 => [N, D, N, L],
        0x2553 => [N, L, N, D],
        0x2554 => [N, D, N, D],
        0x2555 => [D, N, N, L],
        0x2556 => [L, N, N, D],
        0x2557 => [D, N, N, D],
        0x2558 => [N, D, L, N],
        0x2559 => [N, L, D, N],
        0x255A => [N, D, D, N],
        0x255B => [D, N, L, N],
        0x255C => [L, N, D, N],
        0x255D => [D, N, D, N],
        0x255E => [N, D, L, L],
        0x255F => [N, L, D, D],
        0x2560 => [N, D, D, D],
        0x2561 => [D, N, L, L],
        0x2562 => [L, N, D, D],
        0x2563 => [D, N, D, D],
        0x2564 => [D, D, N, L],
        0x2565 => [L, L, N, D],
        0x2566 => [D, D, N, D],
        0x2567 => [D, D, L, N],
        0x2568 => [L, L, D, N],
        0x2569 => [D, D, D, N],
        0x256A => [D, D, L, L],
        0x256B => [L, L, D, D],
        0x256C => [D, D, D, D],
        // Half lines.
        0x2574 => [L, N, N, N],
        0x2575 => [N, N, L, N],
        0x2576 => [N, L, N, N],
        0x2577 => [N, N, N, L],
        0x2578 => [H, N, N, N],
        0x2579 => [N, N, H, N],
        0x257A => [N, H, N, N],
        0x257B => [N, N, N, H],
        0x257C => [L, H, N, N],
        0x257D => [N, N, L, H],
        0x257E => [H, L, N, N],
        0x257F => [N, N, H, L],
        _ => return None,
    };
    Some(a)
}

/// Total perpendicular extent of a line of style `s`.
fn span(s: S, t: u32) -> u32 {
    match s {
        S::N => 0,
        S::L => t,
        S::H => heavy_thickness(t),
        S::D => 3 * t,
    }
}

/// Where each bar of an arm of style `s` lies across a cell dimension `n`:
/// the `(start, end)` pixel ranges, centred.
fn bars(s: S, t: u32, n: u32) -> Vec<(i32, i32)> {
    let total = span(s, t);
    let o = (n as i32 - total as i32) / 2;
    match s {
        S::N => vec![],
        S::D => vec![(o, o + t as i32), (o + 2 * t as i32, o + 3 * t as i32)],
        _ => vec![(o, o + total as i32)],
    }
}

fn box_drawing(m: &mut Mask, cp: u32) {
    let (cw, ch) = (m.w, m.h);
    let t = light_thickness(cw, ch);
    match cp {
        0x2504..=0x250B | 0x254C..=0x254F => return dashed(m, cp, t),
        0x256D..=0x2570 => return arc(m, cp, t),
        0x2571..=0x2573 => return diagonals(m, cp, t),
        _ => {}
    }
    let Some([l, r, u, d]) = arms(cp) else { return };
    let (cwi, chi) = (cw as i32, ch as i32);
    // The vertical structure's x-extent and the horizontal one's y-extent.
    let v_span = span(u, t).max(span(d, t));
    let h_span = span(l, t).max(span(r, t));
    let (vs0, vs1) = if v_span == 0 {
        (cwi / 2, cwi / 2)
    } else {
        let o = (cwi - v_span as i32) / 2;
        (o, o + v_span as i32)
    };
    let (hs0, hs1) = if h_span == 0 {
        (chi / 2, chi / 2)
    } else {
        let o = (chi - h_span as i32) / 2;
        (o, o + h_span as i32)
    };
    let ti = t as i32;
    let v_double = u == S::D || d == S::D;
    let h_double = l == S::D || r == S::D;

    // Horizontal arms: right (+1) and left (-1).
    for (arm, sign, opposite) in [(r, 1, l), (l, -1, r)] {
        if arm == S::N {
            continue;
        }
        for (i, (b0, b1)) in bars(arm, t, ch).into_iter().enumerate() {
            // Which perpendicular arm borders this bar: the upper bar (or the
            // only bar of a single line) borders `u`; the lower borders `d`.
            let side = if arm == S::D {
                if i == 0 { u } else { d }
            } else {
                S::N
            };
            let inner = if arm == S::D {
                // Double bar: stop at the near edge of the adjoining arm, or run
                // through to the far edge of the vertical structure.
                if side == S::N {
                    if sign > 0 { vs0 } else { vs1 }
                } else {
                    let sp = span(side, t) as i32;
                    let o = (cwi - sp) / 2;
                    if side == S::D {
                        if sign > 0 { o + 2 * ti } else { o + ti }
                    } else if sign > 0 {
                        o
                    } else {
                        o + sp
                    }
                }
            } else {
                // Single bar: through to the far edge, unless it is the stem
                // of a tee on a double vertical, where it stops at the near bar.
                let tee = v_double && u != S::N && d != S::N && opposite == S::N;
                match (tee, sign > 0) {
                    (true, true) => vs1 - ti,
                    (true, false) => vs0 + ti,
                    (false, true) => vs0,
                    (false, false) => vs1,
                }
            };
            if sign > 0 {
                m.rect(inner, b0, cwi, b1)
            } else {
                m.rect(0, b0, inner, b1)
            }
        }
    }
    // Vertical arms: down (+1) and up (-1).
    for (arm, sign, opposite) in [(d, 1, u), (u, -1, d)] {
        if arm == S::N {
            continue;
        }
        for (i, (b0, b1)) in bars(arm, t, cw).into_iter().enumerate() {
            let side = if arm == S::D {
                if i == 0 { l } else { r }
            } else {
                S::N
            };
            let inner = if arm == S::D {
                if side == S::N {
                    if sign > 0 { hs0 } else { hs1 }
                } else {
                    let sp = span(side, t) as i32;
                    let o = (chi - sp) / 2;
                    if sign > 0 { o + sp } else { o }
                }
            } else {
                let tee = h_double && l != S::N && r != S::N && opposite == S::N;
                match (tee, sign > 0) {
                    (true, true) => hs1 - ti,
                    (true, false) => hs0 + ti,
                    (false, true) => hs0,
                    (false, false) => hs1,
                }
            };
            if sign > 0 {
                m.rect(b0, inner, b1, chi)
            } else {
                m.rect(b0, 0, b1, inner)
            }
        }
    }
}

/// Dashed lines: `n` dashes per cell with a gap that repeats across cells.
fn dashed(m: &mut Mask, cp: u32, t: u32) {
    let (n, heavy, vertical) = match cp {
        0x2504 => (3, false, false),
        0x2505 => (3, true, false),
        0x2506 => (3, false, true),
        0x2507 => (3, true, true),
        0x2508 => (4, false, false),
        0x2509 => (4, true, false),
        0x250A => (4, false, true),
        0x250B => (4, true, true),
        0x254C => (2, false, false),
        0x254D => (2, true, false),
        0x254E => (2, false, true),
        _ => (2, true, true),
    };
    let thick = if heavy { heavy_thickness(t) } else { t };
    let (along, across) = if vertical { (m.h, m.w) } else { (m.w, m.h) };
    let o = (across as i32 - thick as i32) / 2;
    let period = along as f32 / n as f32;
    // Half a gap on each side of every dash: the gap between two dashes and
    // the one across a cell boundary are the same width.
    let half_gap = (period / 3.0).round().max(1.0) / 2.0;
    for i in 0..n {
        let a = (i as f32 * period + half_gap).ceil() as i32;
        let b = (((i + 1) as f32) * period - half_gap).floor() as i32;
        let b = b.max(a + 1);
        if vertical {
            m.rect(o, a, o + thick as i32, b)
        } else {
            m.rect(a, o, b, o + thick as i32)
        }
    }
}

/// Distance from `(px, py)` to the segment `a → b`.
fn seg_dist(px: f32, py: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    let t = if len2 == 0.0 {
        0.0
    } else {
        (((px - a.0) * dx + (py - a.1) * dy) / len2).clamp(0.0, 1.0)
    };
    ((px - (a.0 + t * dx)).powi(2) + (py - (a.1 + t * dy)).powi(2)).sqrt()
}

/// Light rounded corners: a quarter ellipse centred on the cell corner
/// opposite the two arms, meeting the straight lines at the cell edges.
fn arc(m: &mut Mask, cp: u32, t: u32) {
    let (cw, ch) = (m.w as f32, m.h as f32);
    let tf = t as f32;
    // Centre lines of the straight light bars (what the neighbours draw).
    let vcx = ((m.w as i32 - t as i32) / 2) as f32 + tf / 2.0;
    let hcy = ((m.h as i32 - t as i32) / 2) as f32 + tf / 2.0;
    // (centre x, centre y) of the ellipse, per corner.
    let (ex, ey) = match cp {
        0x256D => (cw, ch), // down and right
        0x256E => (0.0, ch),
        0x256F => (0.0, 0.0),
        _ => (cw, 0.0),
    };
    let (rx, ry) = ((vcx - ex).abs(), (hcy - ey).abs());
    m.shape(|x, y| {
        let (nx, ny) = ((x - ex) / rx, (y - ey) / ry);
        let r = (nx * nx + ny * ny).sqrt();
        if r == 0.0 {
            return false;
        }
        // First-order distance to the ellipse, in pixels.
        let grad = ((nx / (rx * r)).powi(2) + (ny / (ry * r)).powi(2)).sqrt();
        ((r - 1.0) / grad).abs() <= tf / 2.0
    });
}

fn diagonals(m: &mut Mask, cp: u32, t: u32) {
    let (cw, ch) = (m.w as f32, m.h as f32);
    let norm = (cw * cw + ch * ch).sqrt();
    let half = t as f32 / 2.0;
    let (up, down) = (cp != 0x2572, cp != 0x2571);
    m.shape(|x, y| {
        // ╱ runs lower-left to upper-right, ╲ upper-left to lower-right.
        (up && ((x * ch + y * cw - cw * ch) / norm).abs() <= half)
            || (down && ((x * ch - y * cw) / norm).abs() <= half)
    });
}

// ---- block elements ---------------------------------------------------------

fn eighths(n: u32, k: u32) -> i32 {
    ((k * n) as f32 / 8.0).round().max(1.0) as i32
}

fn block_element(m: &mut Mask, cp: u32) {
    let (cw, ch) = (m.w as i32, m.h as i32);
    let (xm, ym) = (cw / 2, ch / 2);
    match cp {
        0x2580 => m.rect(0, 0, cw, ym),
        // Halves use the same split as ▀ / ▐ so complementary halves tile exactly.
        0x2584 => m.rect(0, ym, cw, ch),
        0x2581..=0x2588 => m.rect(0, ch - eighths(m.h, cp - 0x2580), cw, ch),
        0x258C => m.rect(0, 0, xm, ch),
        0x2589..=0x258F => m.rect(0, 0, eighths(m.w, 0x2590 - cp), ch),
        0x2590 => m.rect(xm, 0, cw, ch),
        0x2591 => m.fill(64),
        0x2592 => m.fill(128),
        0x2593 => m.fill(191),
        0x2594 => m.rect(0, 0, cw, eighths(m.h, 1)),
        0x2595 => m.rect(cw - eighths(m.w, 1), 0, cw, ch),
        _ => {
            // 2596..=259F: quadrants, as a bit set (TL=1, TR=2, BL=4, BR=8).
            let q = match cp {
                0x2596 => 4,
                0x2597 => 8,
                0x2598 => 1,
                0x2599 => 1 | 4 | 8,
                0x259A => 1 | 8,
                0x259B => 1 | 2 | 4,
                0x259C => 1 | 2 | 8,
                0x259D => 2,
                0x259E => 2 | 4,
                _ => 2 | 4 | 8,
            };
            if q & 1 != 0 {
                m.rect(0, 0, xm, ym)
            }
            if q & 2 != 0 {
                m.rect(xm, 0, cw, ym)
            }
            if q & 4 != 0 {
                m.rect(0, ym, xm, ch)
            }
            if q & 8 != 0 {
                m.rect(xm, ym, cw, ch)
            }
        }
    }
}

/// Sextants: a 2×3 grid; `n` indexes the 60 patterns that are not empty,
/// full, or a plain half (those exist as other characters).
fn sextant(m: &mut Mask, n: u32) {
    let mut bits = n + 1;
    if bits >= 21 {
        bits += 1;
    }
    if bits >= 42 {
        bits += 1;
    }
    let (cw, ch) = (m.w as i32, m.h as i32);
    let xs = [0, cw / 2, cw];
    let ys = [
        0,
        (ch as f32 / 3.0).round() as i32,
        (2.0 * ch as f32 / 3.0).round() as i32,
        ch,
    ];
    for row in 0..3 {
        for col in 0..2 {
            if bits >> (row * 2 + col) & 1 == 1 {
                m.rect(xs[col], ys[row], xs[col + 1], ys[row + 1]);
            }
        }
    }
}

/// Braille: eight round dots in a 2×4 lattice.
fn braille(m: &mut Mask, bits: u32) {
    let (cw, ch) = (m.w as f32, m.h as f32);
    let spacing = (cw / 2.0).min(ch / 4.0);
    let r = (spacing * 0.36).max(0.8);
    // Dot bit → (column, row): 1,2,3 down the left; 4,5,6 down the right; 7, 8 below.
    const POS: [(u32, u32); 8] = [
        (0, 0),
        (0, 1),
        (0, 2),
        (1, 0),
        (1, 1),
        (1, 2),
        (0, 3),
        (1, 3),
    ];
    for (bit, (col, row)) in POS.into_iter().enumerate() {
        if bits >> bit & 1 == 0 {
            continue;
        }
        let (cx, cy) = (
            cw * (0.25 + 0.5 * col as f32),
            ch * (0.125 + 0.25 * row as f32),
        );
        m.shape(|x, y| (x - cx).powi(2) + (y - cy).powi(2) <= r * r);
    }
}

// ---- Powerline --------------------------------------------------------------

fn powerline(m: &mut Mask, cp: u32) {
    let (cw, ch) = (m.w as f32, m.h as f32);
    let t = light_thickness(m.w, m.h) as f32;
    // Half-width of the triangle at height y (0 at the tips).
    let tri = |y: f32| cw * (1.0 - (2.0 * y / ch - 1.0).abs());
    match cp {
        0xE0B0 => m.shape(|x, y| x <= tri(y)),
        0xE0B2 => m.shape(|x, y| cw - x <= tri(y)),
        0xE0B1 => m.shape(|x, y| {
            seg_dist(x, y, (0.0, 0.0), (cw, ch / 2.0)).min(seg_dist(
                x,
                y,
                (cw, ch / 2.0),
                (0.0, ch),
            )) <= t / 2.0
        }),
        0xE0B3 => m.shape(|x, y| {
            seg_dist(x, y, (cw, 0.0), (0.0, ch / 2.0)).min(seg_dist(
                x,
                y,
                (0.0, ch / 2.0),
                (cw, ch),
            )) <= t / 2.0
        }),
        0xE0B4 | 0xE0B6 => {
            let flip = cp == 0xE0B6;
            m.shape(|x, y| {
                let x = if flip { cw - x } else { x };
                (x / cw).powi(2) + ((y - ch / 2.0) / (ch / 2.0)).powi(2) <= 1.0
            });
        }
        0xE0B5 | 0xE0B7 => {
            let flip = cp == 0xE0B7;
            m.shape(|x, y| {
                let x = if flip { cw - x } else { x };
                let (nx, ny) = (x / cw, (y - ch / 2.0) / (ch / 2.0));
                let r = (nx * nx + ny * ny).sqrt();
                r > 0.0 && ((r - 1.0) * cw.min(ch / 2.0)).abs() <= t / 2.0
            });
        }
        0xE0A0 => branch_icon(m, t),
        0xE0A1 => line_number_icon(m, t),
        _ => lock_icon(m, t),
    }
}

fn branch_icon(m: &mut Mask, t: f32) {
    let (cw, ch) = (m.w as f32, m.h as f32);
    let r = (cw * 0.14).max(1.5);
    let nodes = [
        (cw * 0.3, ch * 0.22),
        (cw * 0.3, ch * 0.78),
        (cw * 0.72, ch * 0.32),
    ];
    m.shape(|x, y| {
        let ring = nodes
            .iter()
            .any(|&(cx, cy)| (((x - cx).powi(2) + (y - cy).powi(2)).sqrt() - r).abs() <= t / 2.0);
        let stem = seg_dist(
            x,
            y,
            (nodes[0].0, nodes[0].1 + r),
            (nodes[1].0, nodes[1].1 - r),
        ) <= t / 2.0;
        let bend = seg_dist(x, y, (nodes[2].0, nodes[2].1 + r), (nodes[2].0, ch * 0.5)) <= t / 2.0
            || seg_dist(x, y, (nodes[2].0, ch * 0.5), (nodes[0].0, ch * 0.66)) <= t / 2.0;
        ring || stem || bend
    });
}

fn line_number_icon(m: &mut Mask, t: f32) {
    let (cw, ch) = (m.w as f32, m.h as f32);
    let p = |x: f32, y: f32| (x * cw, y * ch);
    let strokes = [
        (p(0.12, 0.25), p(0.12, 0.75)),
        (p(0.12, 0.75), p(0.42, 0.75)),
        (p(0.56, 0.75), p(0.56, 0.25)),
        (p(0.56, 0.25), p(0.88, 0.75)),
        (p(0.88, 0.75), p(0.88, 0.25)),
    ];
    m.shape(|x, y| {
        strokes
            .iter()
            .any(|&(a, b)| seg_dist(x, y, a, b) <= t / 2.0)
    });
}

fn lock_icon(m: &mut Mask, t: f32) {
    let (cw, ch) = (m.w as f32, m.h as f32);
    m.shape(|x, y| {
        let body = x >= cw * 0.2 && x <= cw * 0.8 && y >= ch * 0.45 && y <= ch * 0.85;
        let (cx, cy, rx, ry) = (cw * 0.5, ch * 0.45, cw * 0.2, ch * 0.22);
        let (nx, ny) = ((x - cx) / rx, (y - cy) / ry);
        let r = (nx * nx + ny * ny).sqrt();
        let shackle = y <= cy && r > 0.0 && ((r - 1.0) * rx.min(ry)).abs() <= t / 2.0;
        body || shackle
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZES: [(u32, u32); 8] = [
        (7, 15),
        (8, 17),
        (9, 18),
        (10, 21),
        (12, 24),
        (17, 34),
        (22, 46),
        (30, 62),
    ];

    fn m(c: char, cw: u32, ch: u32) -> Mask {
        rasterize(c, cw, ch).unwrap_or_else(|| panic!("{c:?} not procedural"))
    }

    fn column(k: &Mask, x: u32) -> Vec<u8> {
        (0..k.h).map(|y| k.at(x, y)).collect()
    }
    fn row(k: &Mask, y: u32) -> Vec<u8> {
        (0..k.w).map(|x| k.at(x, y)).collect()
    }

    #[test]
    fn masks_are_exactly_the_cell_size_and_only_procedural_chars_rasterise() {
        for (cw, ch) in SIZES {
            for c in ['─', '┼', '█', '⣿', '\u{1FB00}', '\u{E0B0}', '╭'] {
                let k = m(c, cw, ch);
                assert_eq!((k.w, k.h, k.data.len() as u32), (cw, ch, cw * ch), "{c:?}");
            }
        }
        assert!(rasterize('a', 8, 16).is_none() && rasterize('─', 0, 16).is_none());
        assert!(is_procedural('╬') && is_procedural('\u{E0A1}') && !is_procedural('\u{E0A3}'));
    }

    #[test]
    fn a_horizontal_line_spans_the_full_width_on_the_same_rows_in_every_cell() {
        for (cw, ch) in SIZES {
            let t = light_thickness(cw, ch);
            let k = m('─', cw, ch);
            let rows: Vec<u32> = (0..ch).filter(|&y| k.at(0, y) == 255).collect();
            assert_eq!(rows.len() as u32, t, "{cw}x{ch}");
            for &y in &rows {
                assert!(
                    row(&k, y).iter().all(|&v| v == 255),
                    "gap in the line at {cw}x{ch}"
                );
            }
            let total: u32 = k.data.iter().map(|&v| u32::from(v == 255)).sum();
            assert_eq!(total, t * cw, "no stray pixels");
        }
    }

    /// The property that matters for TUIs: whatever arm leaves a cell, the
    /// pixels at that cell edge equal the edge of the plain straight line of
    /// the same style, so the neighbour's arm continues it exactly.
    #[test]
    fn every_arm_meets_the_cell_edge_exactly_like_a_straight_line() {
        let straight = |s: S, horizontal: bool| match (s, horizontal) {
            (S::L, true) => '─',
            (S::H, true) => '━',
            (S::D, true) => '═',
            (S::L, false) => '│',
            (S::H, false) => '┃',
            _ => '║',
        };
        for (cw, ch) in SIZES {
            for cp in 0x2500..=0x257Fu32 {
                let Some([l, r, u, d]) = arms(cp) else {
                    continue;
                };
                let c = char::from_u32(cp).unwrap();
                let k = m(c, cw, ch);
                // The profile a neighbour expects at each edge.
                let checks = [
                    (l, true, column(&k, 0), 0u32),
                    (r, true, column(&k, cw - 1), cw - 1),
                    (u, false, row(&k, 0), 0),
                    (d, false, row(&k, ch - 1), ch - 1),
                ];
                for (s, horizontal, edge, at) in checks {
                    if s == S::N {
                        continue;
                    }
                    let reference = m(straight(s, horizontal), cw, ch);
                    let want = if horizontal {
                        column(&reference, at)
                    } else {
                        row(&reference, at)
                    };
                    assert_eq!(edge, want, "{c:?} {s:?} edge at {cw}x{ch}");
                }
            }
        }
    }

    #[test]
    fn arms_that_do_not_exist_leave_their_edge_empty() {
        for (cw, ch) in SIZES {
            let k = m('┌', cw, ch);
            assert!(column(&k, 0).iter().all(|&v| v == 0), "┌ has no left arm");
            assert!(row(&k, 0).iter().all(|&v| v == 0), "┌ has no up arm");
            assert!(column(&k, cw - 1).contains(&255));
            assert!(row(&k, ch - 1).contains(&255));
        }
    }

    #[test]
    fn corners_join_without_a_notch() {
        // ┌ + the straight lines it touches: the corner square is solid.
        let (cw, ch) = (9, 18);
        let k = m('┌', cw, ch);
        let t = light_thickness(cw, ch);
        let (vx0, hy0) = ((cw - t) / 2, (ch - t) / 2);
        for y in hy0..hy0 + t {
            for x in vx0..vx0 + t {
                assert_eq!(k.at(x, y), 255, "hole in the corner at ({x},{y})");
            }
        }
        // Nothing up-left of the joint.
        assert_eq!(k.at(vx0.saturating_sub(1), hy0.saturating_sub(1)), 0);
    }

    #[test]
    fn double_box_corner_has_an_outer_and_an_inner_joint() {
        let (cw, ch) = (12, 24);
        let t = light_thickness(cw, ch);
        let k = m('╔', cw, ch);
        let o = (cw - 3 * t) / 2;
        let ho = (ch - 3 * t) / 2;
        // Outer corner pixel is solid; the channel between the bars is open.
        assert_eq!(k.at(o, ho), 255);
        assert_eq!(k.at(o + t, ho + t), 0, "the gap inside the outer bars");
        // Both horizontal bars reach the right edge.
        assert_eq!(k.at(cw - 1, ho), 255);
        assert_eq!(k.at(cw - 1, ho + 2 * t), 255);
        assert_eq!(k.at(cw - 1, ho + t), 0);
        // ╬ keeps the centre open.
        let x = m('╬', cw, ch);
        assert_eq!(x.at(cw / 2, ch / 2), 0, "the middle of ╬ is hollow");
    }

    #[test]
    fn heavy_is_thicker_than_light_and_both_are_centred() {
        for (cw, ch) in SIZES {
            let light = m('─', cw, ch);
            let heavy = m('━', cw, ch);
            let count = |k: &Mask| (0..ch).filter(|&y| k.at(0, y) == 255).count() as u32;
            assert!(count(&heavy) > count(&light));
            let first = |k: &Mask| (0..ch).find(|&y| k.at(0, y) == 255).unwrap();
            let (lf, hf) = (first(&light), first(&heavy));
            let (lc, hc) = (
                lf as f32 + count(&light) as f32 / 2.0,
                hf as f32 + count(&heavy) as f32 / 2.0,
            );
            assert!((lc - hc).abs() <= 1.0, "centres {lc} vs {hc} at {cw}x{ch}");
        }
    }

    #[test]
    fn dashes_repeat_identically_cell_to_cell() {
        for (cw, ch) in SIZES.into_iter().filter(|&(cw, _)| cw >= 10) {
            for c in ['┄', '┈', '╌', '┆', '┊', '╎'] {
                let k = m(c, cw, ch);
                let vertical = matches!(c, '┆' | '┊' | '╎');
                // First and last pixels along the axis are the gap, so
                // adjacent cells never fuse two dashes into one.
                let (first, last) = if vertical {
                    (row(&k, 0), row(&k, ch - 1))
                } else {
                    (column(&k, 0), column(&k, cw - 1))
                };
                assert!(
                    first.iter().chain(&last).all(|&v| v == 0),
                    "{c:?} at {cw}x{ch}"
                );
                assert!(k.data.contains(&255));
            }
        }
    }

    #[test]
    fn rounded_corners_meet_the_straight_lines_at_the_edges() {
        for (cw, ch) in SIZES {
            // ╭ goes right and down.
            let k = m('╭', cw, ch);
            let v = m('│', cw, ch);
            let h = m('─', cw, ch);
            let covered = |a: &[u8], b: &[u8]| {
                a.iter()
                    .zip(b)
                    .filter(|(_, w)| **w == 255)
                    .all(|(g, _)| *g >= 128)
            };
            assert!(
                covered(&row(&k, ch - 1), &row(&v, ch - 1)),
                "╭ bottom edge at {cw}x{ch}"
            );
            assert!(
                covered(&column(&k, cw - 1), &column(&h, cw - 1)),
                "╭ right edge at {cw}x{ch}"
            );
            // And it does not reach the opposite edges.
            assert!(row(&k, 0).iter().all(|&v| v == 0) && column(&k, 0).iter().all(|&v| v == 0));
        }
    }

    #[test]
    fn diagonals_are_symmetric_and_cross_in_the_middle() {
        for (cw, ch) in SIZES {
            let x = m('╳', cw, ch);
            let (up, down) = (m('╱', cw, ch), m('╲', cw, ch));
            assert!(
                x.data
                    .iter()
                    .zip(up.data.iter().zip(&down.data))
                    .all(|(&b, (&p, &q))| b >= p.max(q)
                        && u32::from(b) <= u32::from(p) + u32::from(q))
            );
            assert!(up.at(cw / 2, ch / 2) > 60 && down.at(cw / 2, ch / 2) > 60);
            assert!(
                up.at(0, 0) == 0 && up.at(cw - 1, ch - 1) == 0,
                "╱ avoids the other diagonal's corners"
            );
        }
    }

    #[test]
    fn block_halves_and_quadrants_tile_with_no_gap_or_overlap() {
        for (cw, ch) in SIZES {
            let sum = |chars: &[char]| {
                let mut acc = vec![0u32; (cw * ch) as usize];
                for &c in chars {
                    for (a, &v) in acc.iter_mut().zip(&m(c, cw, ch).data) {
                        *a += u32::from(v == 255);
                    }
                }
                acc
            };
            assert!(sum(&['▀', '▄']).iter().all(|&n| n == 1), "▀+▄ at {cw}x{ch}");
            assert!(sum(&['▌', '▐']).iter().all(|&n| n == 1), "▌+▐ at {cw}x{ch}");
            assert!(
                sum(&['▘', '▝', '▖', '▗']).iter().all(|&n| n == 1),
                "quadrants at {cw}x{ch}"
            );
            assert!(sum(&['█']).iter().all(|&n| n == 1));
            // ▙ = ▘ + ▖ + ▗ ; ▟ = ▝ + ▖ + ▗ ; ▚ = ▘ + ▗.
            assert_eq!(m('▙', cw, ch).data, m_or(&['▘', '▖', '▗'], cw, ch).data);
            assert_eq!(m('▟', cw, ch).data, m_or(&['▝', '▖', '▗'], cw, ch).data);
            assert_eq!(m('▚', cw, ch).data, m_or(&['▘', '▗'], cw, ch).data);
        }
    }

    fn m_or(chars: &[char], cw: u32, ch: u32) -> Mask {
        let mut out = Mask::new(cw, ch);
        for &c in chars {
            for (a, &v) in out.data.iter_mut().zip(&m(c, cw, ch).data) {
                *a = (*a).max(v);
            }
        }
        out
    }

    #[test]
    fn eighth_blocks_grow_monotonically_to_a_full_cell() {
        for (cw, ch) in SIZES {
            let area = |c: char| m(c, cw, ch).data.iter().filter(|&&v| v == 255).count();
            let lower: Vec<usize> = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█']
                .iter()
                .map(|&c| area(c))
                .collect();
            assert!(
                lower.windows(2).all(|w| w[0] < w[1]),
                "{lower:?} at {cw}x{ch}"
            );
            assert_eq!(lower[7], (cw * ch) as usize);
            let left: Vec<usize> = ['▏', '▎', '▍', '▌', '▋', '▊', '▉', '█']
                .iter()
                .map(|&c| area(c))
                .collect();
            assert!(
                left.windows(2).all(|w| w[0] <= w[1]),
                "{left:?} at {cw}x{ch}"
            );
            // Lower blocks sit on the bottom edge, left blocks on the left edge.
            assert_eq!(m('▃', cw, ch).at(0, ch - 1), 255);
            assert_eq!(m('▍', cw, ch).at(0, 0), 255);
        }
    }

    #[test]
    fn shades_are_uniform_quarter_half_three_quarter_coverage() {
        let k = m('▒', 8, 16);
        assert!(k.data.iter().all(|&v| v == 128));
        assert!(
            m('░', 8, 16).data.iter().all(|&v| v == 64)
                && m('▓', 8, 16).data.iter().all(|&v| v == 191)
        );
    }

    #[test]
    fn sextants_map_to_their_cells() {
        let (cw, ch) = (12, 24);
        let cell = |k: &Mask, col: u32, r: u32| k.at(col * cw / 2 + 1, r * ch / 3 + 1) == 255;
        let one = m('\u{1FB00}', cw, ch); // SEXTANT-1: top left only
        assert!(cell(&one, 0, 0) && !cell(&one, 1, 0) && !cell(&one, 0, 1) && !cell(&one, 1, 2));
        let k = m('\u{1FB13}', cw, ch); // SEXTANT-35: middle left + bottom left
        assert!(
            cell(&k, 0, 1)
                && cell(&k, 0, 2)
                && !cell(&k, 0, 0)
                && !cell(&k, 1, 1)
                && !cell(&k, 1, 2)
        );
        let last = m('\u{1FB3B}', cw, ch); // SEXTANT-23456: all but top left
        assert!(!cell(&last, 0, 0) && cell(&last, 1, 0) && cell(&last, 0, 1) && cell(&last, 1, 2));
        // Left and right halves are other characters, so no sextant equals them.
        let half = m('▌', cw, ch).data;
        for cp in 0x1FB00..=0x1FB3Bu32 {
            assert_ne!(m(char::from_u32(cp).unwrap(), cw, ch).data, half, "{cp:X}");
        }
    }

    #[test]
    fn braille_draws_one_blob_per_set_dot_at_its_lattice_position() {
        let (cw, ch) = (10, 20);
        let all = m('⣿', cw, ch);
        let none = m('\u{2800}', cw, ch);
        assert!(none.data.iter().all(|&v| v == 0));
        let at = |k: &Mask, col: f32, r: f32| {
            k.at(
                (cw as f32 * (0.25 + 0.5 * col)) as u32,
                (ch as f32 * (0.125 + 0.25 * r)) as u32,
            )
        };
        for col in [0.0, 1.0] {
            for r in 0..4 {
                assert!(at(&all, col, r as f32) > 200, "dot {col},{r}");
            }
        }
        // Dot 1 only: the other lattice points are empty.
        let one = m('\u{2801}', cw, ch);
        assert!(at(&one, 0.0, 0.0) > 200 && at(&one, 1.0, 0.0) == 0 && at(&one, 0.0, 3.0) == 0);
        // Dot 8 only is bottom-right.
        let eight = m('\u{2880}', cw, ch);
        assert!(at(&eight, 0.0, 3.0) > 200 || at(&eight, 1.0, 3.0) > 200);
    }

    #[test]
    fn powerline_triangles_fill_the_cell_edge_and_taper() {
        for (cw, ch) in SIZES {
            let k = m('\u{E0B0}', cw, ch);
            assert!(
                column(&k, 0).iter().filter(|&&v| v > 200).count() as u32 >= ch - 2,
                "base edge at {cw}x{ch}"
            );
            assert!(
                k.at(cw - 1, ch / 2) > 0 || k.at(cw - 1, ch / 2 - 1) > 0,
                "tip reaches the far edge"
            );
            assert_eq!(k.at(cw - 1, 0), 0);
            // E0B2 is the mirror image.
            let l = m('\u{E0B2}', cw, ch);
            for y in 0..ch {
                for x in 0..cw {
                    assert_eq!(
                        k.at(x, y),
                        l.at(cw - 1 - x, y),
                        "E0B0/E0B2 mirror at ({x},{y}) {cw}x{ch}"
                    );
                }
            }
            // The chevron is hollow where the triangle is solid.
            let c = m('\u{E0B1}', cw, ch);
            assert!(c.at(1, ch / 2) == 0 && c.data.iter().any(|&v| v > 200));
        }
    }

    #[test]
    fn every_supported_codepoint_draws_something_except_empty_braille() {
        let ranges = [
            0x2500..=0x259Fu32,
            0x2800..=0x28FF,
            0x1FB00..=0x1FB3B,
            0xE0A0..=0xE0A2,
            0xE0B0..=0xE0B7,
        ];
        for cp in ranges.into_iter().flatten().filter(|&cp| cp != 0x2800) {
            let k = m(char::from_u32(cp).unwrap(), 9, 18);
            assert!(k.data.iter().any(|&v| v > 0), "U+{cp:04X} drew nothing");
        }
    }
}
