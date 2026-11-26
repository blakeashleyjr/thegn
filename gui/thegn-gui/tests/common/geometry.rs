//! The text-geometry guard: what every list surface must satisfy, computed
//! from what the painter already records (the text runs it drew and the hit
//! regions it registered), so a new surface is covered with no per-surface
//! code.
//!
//! The rules, for every zone that was painted:
//!
//! 1. **No collisions.** No two text runs' ink rectangles intersect (more than
//!    [`EPS`] px in both directions). A two-line row laid out at one-line
//!    height makes its caption collide with the next row's title.
//! 2. **No escaping the row.** A run belongs to the smallest hit region that
//!    contains its centre (a row, a chip, a button, the box); its ink must lie
//!    inside that region. A caption hanging below its row fails here even
//!    when nothing is underneath it.
//! 3. **No escaping the surface.** In a modal zone (palette, dialog, menu,
//!    chrome box, toasts, tooltip) every run lies inside the zone's regions'
//!    union box and inside the window.
//!
//! "Ink" is [`TextRun::ink`]: the pen, the drawn advance, one line of the
//! run's own style, centred in the band it was drawn in.

#![allow(dead_code)]

use thegn_gfx::Rect;
use thegn_gui::layout::intersect;
use thegn_gui::ui::hit_map::Region;
use thegn_gui::ui::painter::TextRun;

/// Overlap (px) tolerated for rounding: runs centre on whole pixels.
pub const EPS: f32 = 1.0;

/// Zones that are layers over the page: the palette, tooltip, dialog, menu,
/// chrome box and toast stack.
pub const MODAL_ZONES: [u32; 6] = [21, 22, 41, 42, 60, 61];

/// Which rule failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rule {
    /// Two runs' ink intersects.
    Collision,
    /// A run's ink leaves the region its centre is in.
    EscapesRegion,
    /// A run leaves its modal zone's box or the window.
    EscapesSurface,
}

/// One failure.
#[derive(Clone, Debug, PartialEq)]
pub struct Violation {
    pub rule: Rule,
    pub zone: u32,
    /// A stable description (texts and rectangles), the dedupe key's tail.
    pub detail: String,
}

/// What one painted zone recorded.
pub struct ZoneRecord<'a> {
    pub zone: u32,
    pub runs: &'a [TextRun],
    pub regions: &'a [Region],
    pub clip: Option<Rect>,
}

fn overlaps(a: Rect, b: Rect) -> bool {
    a.x + EPS < b.x + b.w && b.x + EPS < a.x + a.w && a.y + EPS < b.y + b.h && b.y + EPS < a.y + a.h
}

fn inside(outer: Rect, inner: Rect) -> bool {
    inner.x >= outer.x - EPS
        && inner.y >= outer.y - EPS
        && inner.x + inner.w <= outer.x + outer.w + EPS
        && inner.y + inner.h <= outer.y + outer.h + EPS
}

fn fmt(r: Rect) -> String {
    format!("({:.0},{:.0} {:.0}x{:.0})", r.x, r.y, r.w, r.h)
}

/// The part of a run that is drawn: its ink within the zone's clip. Empty
/// when the run is virtualised outside it.
fn visible(run: &TextRun, clip: Option<Rect>) -> Option<Rect> {
    let ink = run.ink();
    if run.text.is_empty() || ink.is_empty() {
        return None;
    }
    let vis = clip.map_or(ink, |c| intersect(ink, c));
    (!vis.is_empty()).then_some(vis)
}

/// The smallest region whose rectangle holds `ink`'s centre. Icon-only
/// buttons (the ones with tooltips) are skipped: they carry no text of their
/// own, and the painter grows their hit area to the minimum target size, which
/// can reach a neighbouring badge. That overlap is a hit-target question
/// (`prop_hit` owns it), not a text one.
fn smallest_containing(regions: &[Region], ink: Rect) -> Option<&Region> {
    let (cx, cy) = (ink.x + ink.w / 2.0, ink.y + ink.h / 2.0);
    regions
        .iter()
        .filter(|r| {
            !r.hit.has_tooltip()
                && !r.rect.is_empty()
                && cx >= r.rect.x
                && cx < r.rect.x + r.rect.w
                && cy >= r.rect.y
                && cy < r.rect.y + r.rect.h
        })
        .min_by(|a, b| {
            (a.rect.w * a.rect.h)
                .partial_cmp(&(b.rect.w * b.rect.h))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
}

/// Every violation of the three rules in `z`; `window` is `(w, h)` in px.
pub fn check(z: &ZoneRecord<'_>, window: (f32, f32)) -> Vec<Violation> {
    let mut out = Vec::new();
    let vis: Vec<Option<Rect>> = z.runs.iter().map(|r| visible(r, z.clip)).collect();

    for (i, a) in vis.iter().enumerate() {
        let Some(a) = *a else { continue };
        for (j, b) in vis.iter().enumerate().skip(i + 1) {
            let Some(b) = *b else { continue };
            if overlaps(a, b) {
                out.push(Violation {
                    rule: Rule::Collision,
                    zone: z.zone,
                    detail: format!(
                        "{:?} {} overlaps {:?} {}",
                        z.runs[i].text,
                        fmt(a),
                        z.runs[j].text,
                        fmt(b)
                    ),
                });
            }
        }
    }

    for (run, v) in z.runs.iter().zip(&vis) {
        let Some(v) = *v else { continue };
        if let Some(r) = smallest_containing(z.regions, v)
            && !inside(r.rect, v)
        {
            out.push(Violation {
                rule: Rule::EscapesRegion,
                zone: z.zone,
                detail: format!(
                    "{:?} {} leaves its region {:?} {}",
                    run.text,
                    fmt(v),
                    r.hit,
                    fmt(r.rect)
                ),
            });
        }
    }

    if MODAL_ZONES.contains(&z.zone) {
        let win = Rect::new(0.0, 0.0, window.0, window.1);
        let bounds = z
            .regions
            .iter()
            .filter(|r| !r.rect.is_empty())
            .map(|r| r.rect)
            .reduce(|a, b| {
                let (x0, y0) = (a.x.min(b.x), a.y.min(b.y));
                let (x1, y1) = ((a.x + a.w).max(b.x + b.w), (a.y + a.h).max(b.y + b.h));
                Rect::new(x0, y0, x1 - x0, y1 - y0)
            });
        for (run, v) in z.runs.iter().zip(&vis) {
            let Some(v) = *v else { continue };
            let in_win = inside(win, v);
            let in_box = bounds.is_none_or(|b| inside(b, v));
            if !in_win || !in_box {
                out.push(Violation {
                    rule: Rule::EscapesSurface,
                    zone: z.zone,
                    detail: format!(
                        "{:?} {} leaves the {} {}",
                        run.text,
                        fmt(v),
                        if in_win { "surface" } else { "window" },
                        fmt(if in_win { bounds.unwrap_or(win) } else { win })
                    ),
                });
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_gfx::Rgba;
    use thegn_gui::hit::Hit;
    use thegn_gui::ui::id::ElementId;

    fn run(text: &str, x: f32, y: f32, band_h: f32, line_h: f32, w: f32) -> TextRun {
        TextRun {
            text: text.into(),
            x,
            y,
            color: Rgba::rgb8(255, 255, 255),
            fit: None,
            w,
            band_h,
            line_h,
        }
    }

    fn region(i: usize, r: Rect) -> Region {
        Region {
            id: ElementId::new(1, &i),
            rect: r,
            hit: Hit::SidebarRow(i),
            enabled: true,
            focusable: false,
        }
    }

    /// The account picker as it was drawn: 28 px rows holding a 20 px title
    /// and a 16 px caption below it.
    fn picker(row_h: f32) -> (Vec<TextRun>, Vec<Region>) {
        let mut runs = Vec::new();
        let mut regions = Vec::new();
        for i in 0..3 {
            let y = 100.0 + i as f32 * row_h;
            regions.push(region(i, Rect::new(10.0, y, 300.0, row_h)));
            runs.push(run("claude · work", 10.0, y, 20.0, 20.0, 120.0));
            runs.push(run("available", 26.0, y + 20.0, 16.0, 16.0, 60.0));
        }
        (runs, regions)
    }

    fn rules(runs: &[TextRun], regions: &[Region]) -> Vec<Rule> {
        let z = ZoneRecord {
            zone: 60,
            runs,
            regions,
            clip: None,
        };
        let mut v: Vec<Rule> = check(&z, (1280.0, 800.0))
            .into_iter()
            .map(|v| v.rule)
            .collect();
        v.sort();
        v.dedup();
        v
    }

    #[test]
    fn the_two_line_row_at_one_line_height_is_caught() {
        let (runs, regions) = picker(28.0);
        let r = rules(&runs, &regions);
        assert!(
            r.contains(&Rule::Collision),
            "caption over the next title: {r:?}"
        );
        assert!(
            r.contains(&Rule::EscapesRegion),
            "caption below its row: {r:?}"
        );
    }

    #[test]
    fn rows_tall_enough_for_both_lines_pass() {
        let (runs, regions) = picker(40.0);
        assert_eq!(rules(&runs, &regions), vec![]);
    }

    #[test]
    fn a_run_wider_than_its_modal_box_is_caught() {
        let regions = vec![region(0, Rect::new(100.0, 100.0, 200.0, 100.0))];
        let runs = vec![run("a long line", 150.0, 120.0, 20.0, 20.0, 300.0)];
        let z = ZoneRecord {
            zone: 21,
            runs: &runs,
            regions: &regions,
            clip: None,
        };
        let v = check(&z, (1280.0, 800.0));
        assert!(v.iter().any(|v| v.rule == Rule::EscapesSurface), "{v:?}");
    }

    #[test]
    fn rows_scrolled_out_of_the_clip_are_not_judged() {
        // Row 1 is built (overscan) but wholly outside the clip.
        let (runs, regions) = picker(28.0);
        let z = ZoneRecord {
            zone: 12,
            runs: &runs[4..],
            regions: &regions[2..],
            clip: Some(Rect::new(0.0, 0.0, 400.0, 90.0)),
        };
        assert!(check(&z, (1280.0, 800.0)).is_empty());
    }
}
