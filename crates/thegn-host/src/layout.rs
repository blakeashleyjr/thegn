//! Chrome layout: the fixed cross the compositor paints around the center pane
//! region — masthead (top, 2 rows: brand/stats + worktree/tab strip),
//! statusbar (bottom, 1 row), sidebar (left), panel (right), center (fills the
//! rest). A flexbox engine (taffy) is overkill for this fixed cross; it earns
//! its keep later for *widget-internal* layout (chip rows etc.). The auto-hide
//! thresholds mirror the current product (panel hides under ~100 cols, sidebar
//! under ~76).

use crate::compositor::Rect;

/// Width thresholds (in columns) below which a surface auto-collapses.
pub const PANEL_MIN_COLS: usize = 100;
pub const SIDEBAR_MIN_COLS: usize = 76;
/// Minimum dimensions for the full terminal workspace frame.
pub const MIN_TERMINAL_COLS: usize = 20;
pub const MIN_TERMINAL_ROWS: usize = 5;

/// Default surface extents.
pub const MASTHEAD_ROWS: usize = 1;
pub const STATUSBAR_ROWS: usize = 1;
pub const SIDEBAR_COLS: usize = 32; // ~20% at 160 cols — room for the two-tier rows + status
pub const PANEL_COLS: usize = 44; // ~27% at 160 cols

// ── Panel width overrides ───────────────────────────────────────────────────
// `[panel] width` / `half_ratio` config plus the separator drag both adjust
// these. Process-global atomics (the one-panel-per-session pattern shared
// with `caps.rs` / `panel::scope`) rather than threading two more params
// through the 13-arg `compute_full_bars` and its ~20 positional call sites.
/// Normal-width columns override; 0 = the `PANEL_COLS` default.
static PANEL_NORMAL_COLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Half-width fraction of the window, stored as percent; 0 = the default 50.
static PANEL_HALF_PCT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Install the `[panel]` width overrides (startup + config reload + drag).
/// Values are clamped to sane bounds; `None`/default restores the built-ins.
pub fn set_panel_width_cfg(normal_cols: Option<usize>, half_ratio: Option<f32>) {
    use std::sync::atomic::Ordering;
    let n = normal_cols.map(|c| c.clamp(30, 200)).unwrap_or(0);
    PANEL_NORMAL_COLS.store(n, Ordering::Relaxed);
    let pct = half_ratio
        .map(|r| (r.clamp(0.3, 0.9) * 100.0) as usize)
        .unwrap_or(0);
    PANEL_HALF_PCT.store(pct, Ordering::Relaxed);
}

/// The panel's resting (Normal) width in columns.
pub fn panel_normal_cols() -> usize {
    match PANEL_NORMAL_COLS.load(std::sync::atomic::Ordering::Relaxed) {
        0 => PANEL_COLS,
        n => n,
    }
}

fn panel_half_ratio() -> f32 {
    match PANEL_HALF_PCT.load(std::sync::atomic::Ordering::Relaxed) {
        0 => 0.5,
        p => p as f32 / 100.0,
    }
}
// ── Sidebar width overrides ─────────────────────────────────────────────────
// `[ui] sidebar_width` / `sidebar_wide_ratio` config, mirroring the panel pair
// above. Same rationale for process-global atomics: the sidebar is one global
// tree per session, and this keeps two more params out of `compute_full_bars`.
/// Resting sidebar width override; 0 = the `SIDEBAR_COLS` default.
static SIDEBAR_NORMAL_COLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Wide-expand fraction of the window, stored as percent; 0 = the default 50.
static SIDEBAR_WIDE_PCT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// The live window width, published by the loop on startup and every resize.
/// Lets width clamps be computed from call sites that carry no geometry (the
/// sidebar key handler); 0 = not yet known, so clamps fall back to the
/// fixed [`SIDEBAR_MAX_WIDTH`].
static WINDOW_COLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Install the `[ui]` sidebar width overrides (startup + config reload).
/// Values are clamped to sane bounds; `None`/default restores the built-ins.
pub fn set_sidebar_width_cfg(normal_cols: Option<usize>, wide_ratio: Option<f32>) {
    use std::sync::atomic::Ordering;
    let n = normal_cols
        .map(|c| c.clamp(SIDEBAR_MIN_WIDTH, 200))
        .unwrap_or(0);
    SIDEBAR_NORMAL_COLS.store(n, Ordering::Relaxed);
    let pct = wide_ratio
        .map(|r| (r.clamp(0.2, 0.9) * 100.0) as usize)
        .unwrap_or(0);
    SIDEBAR_WIDE_PCT.store(pct, Ordering::Relaxed);
}

/// The sidebar's resting width in columns, before the user's own nudge/drag.
pub fn sidebar_default_cols() -> usize {
    match SIDEBAR_NORMAL_COLS.load(std::sync::atomic::Ordering::Relaxed) {
        0 => SIDEBAR_COLS,
        n => n,
    }
}

/// The fraction of the window the Wide expand (`e`) claims.
pub fn sidebar_wide_ratio() -> f32 {
    match SIDEBAR_WIDE_PCT.load(std::sync::atomic::Ordering::Relaxed) {
        0 => 0.5,
        p => p as f32 / 100.0,
    }
}

/// Publish the live window width for the width clamps below.
pub fn set_window_cols(cols: usize) {
    WINDOW_COLS.store(cols, std::sync::atomic::Ordering::Relaxed);
}

/// The widest the sidebar may be nudged or dragged: ~half the window, so the
/// fine-grained path shares one ceiling with the Wide expand instead of
/// stopping short at a fixed 48. Never below [`SIDEBAR_MIN_WIDTH`], and falls
/// back to [`SIDEBAR_MAX_WIDTH`] before the loop has published a width.
pub fn sidebar_max_width() -> usize {
    match WINDOW_COLS.load(std::sync::atomic::Ordering::Relaxed) {
        0 => SIDEBAR_MAX_WIDTH,
        c => (c / 2).max(SIDEBAR_MIN_WIDTH),
    }
}

/// The slim collapsed rail's fixed width: an activity dot + one initial.
pub const RAIL_COLS: usize = 4;

/// The strip is suppressed when the band is too short to give it ≥ this many rows
/// while leaving the center at least this many — i.e. the strip never starves the
/// center. (Each pin also keeps a 1-row label header.)
pub const STRIP_MIN_ROWS: usize = 3;

/// The right panel's width state, cycled by `e` while the panel is focused.
/// `Normal` is the resting reading width; `Half` claims half the window; `Full`
/// fills the whole band (sidebar + center suppressed), bounded only by the top
/// masthead and bottom statusbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PanelWidth {
    #[default]
    Normal,
    Half,
    Full,
}

impl PanelWidth {
    /// Advance Normal → Half → Full → Normal.
    #[must_use]
    pub fn cycle(self) -> Self {
        match self {
            PanelWidth::Normal => PanelWidth::Half,
            PanelWidth::Half => PanelWidth::Full,
            PanelWidth::Full => PanelWidth::Normal,
        }
    }

    /// The reverse cycle (`E`): Full → Half → Normal → Full — so shrinking
    /// from Half never has to pass through Full first.
    #[must_use]
    pub fn cycle_back(self) -> Self {
        match self {
            PanelWidth::Normal => PanelWidth::Full,
            PanelWidth::Half => PanelWidth::Normal,
            PanelWidth::Full => PanelWidth::Half,
        }
    }

    /// Whether the panel is widened past its resting size (drives deep content).
    pub fn is_expanded(self) -> bool {
        !matches!(self, PanelWidth::Normal)
    }

    /// Stable key for persistence.
    pub fn as_key(self) -> &'static str {
        match self {
            PanelWidth::Normal => "normal",
            PanelWidth::Half => "half",
            PanelWidth::Full => "full",
        }
    }

    pub fn from_key(s: &str) -> Self {
        match s {
            "half" => PanelWidth::Half,
            "full" => PanelWidth::Full,
            _ => PanelWidth::Normal,
        }
    }
}

/// The sidebar's display mode, cycled by `ToggleSidebar` (Ctrl+Alt+S):
/// `Full` is the wide rich panel; `Rail` is the slim always-on activity strip
/// (dots + initials); `Hidden` reclaims the columns for the center.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SidebarMode {
    #[default]
    Full,
    Rail,
    Hidden,
}

impl SidebarMode {
    /// Advance Full → Rail → Hidden → Full.
    #[must_use]
    pub fn cycle(self) -> Self {
        match self {
            SidebarMode::Full => SidebarMode::Rail,
            SidebarMode::Rail => SidebarMode::Hidden,
            SidebarMode::Hidden => SidebarMode::Full,
        }
    }

    /// Stable key for persistence.
    pub fn as_key(self) -> &'static str {
        match self {
            SidebarMode::Full => "full",
            SidebarMode::Rail => "rail",
            SidebarMode::Hidden => "hidden",
        }
    }

    pub fn from_key(s: &str) -> Self {
        match s {
            "rail" => SidebarMode::Rail,
            "hidden" => SidebarMode::Hidden,
            _ => SidebarMode::Full,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChromeLayout {
    /// The single-row bar above everything: text brand left, stats right.
    pub masthead: Rect,
    /// A 1-row horizontal rule between the masthead and the column band —
    /// the seam that caps the columns at a shared top level. Zero-row rect on
    /// terminals too short to spare it.
    pub divider: Rect,
    pub statusbar: Rect,
    pub sidebar: Option<Rect>,
    pub panel: Option<Rect>,
    /// Column index of the 1-col separator between the sidebar and the center
    /// (`None` when the sidebar is hidden).
    pub sep_left: Option<usize>,
    /// Column index of the 1-col separator between the center and the panel.
    pub sep_right: Option<usize>,
    /// The center column's tab bar (worktree label + tab chips), directly
    /// below the divider — level with the sidebar header and the panel's
    /// DIFF/FILES/PR/CHECKS switcher. Zero-row rect on tiny terminals.
    pub center_tabs: Rect,
    /// The top pinned-program strip, when visible (spans the center's columns,
    /// directly below the center tab bar). `None` when hidden or too short.
    pub strip: Option<Rect>,
    pub center: Rect,
    /// The bottom drawer's content rect (where the file-manager PTY composites),
    /// when visible. `"full"` width spans the whole band bottom (sidebar/center/
    /// panel all shorten); `"center"` spans only the center column. `None` when
    /// closed or the band is too short to spare it.
    pub drawer: Option<Rect>,
    /// The 1-row horizontal rule directly above the drawer (spans the drawer's
    /// columns). `None` whenever `drawer` is `None`.
    pub drawer_divider: Option<Rect>,
}

impl ChromeLayout {
    /// Row 0 of the masthead: brand + stats cluster.
    pub fn masthead_stats_row(&self) -> Rect {
        Rect {
            x: self.masthead.x,
            y: self.masthead.y,
            cols: self.masthead.cols,
            rows: self.masthead.rows.min(1),
        }
    }
}

/// Floor for the sidebar width when adjusted at runtime (item 25).
pub const SIDEBAR_MIN_WIDTH: usize = 12;
/// Ceiling used only before the loop has published a window width; the live
/// ceiling is [`sidebar_max_width`] (~half the window).
pub const SIDEBAR_MAX_WIDTH: usize = 48;

/// Compute the chrome cross with the default sidebar width and no strip.
/// (Convenience used by tests; the live loop calls [`compute_full`] with the
/// runtime sidebar width + strip state.)
#[allow(dead_code)]
pub fn compute(cols: usize, rows: usize, want_sidebar: bool, want_panel: bool) -> ChromeLayout {
    compute_full(
        cols,
        rows,
        want_sidebar,
        want_panel,
        false,
        PanelWidth::Normal,
        SIDEBAR_COLS,
        false,
        0.0,
        0,
        false,
    )
}

/// Compute the chrome cross with an explicit sidebar width, no strip.
#[allow(dead_code)]
pub fn compute_with_width(
    cols: usize,
    rows: usize,
    want_sidebar: bool,
    want_panel: bool,
    sidebar_cols: usize,
) -> ChromeLayout {
    compute_full(
        cols,
        rows,
        want_sidebar,
        want_panel,
        false,
        PanelWidth::Normal,
        sidebar_cols,
        false,
        0.0,
        0,
        false,
    )
}

/// Compute the chrome cross, reserving a top strip of `strip_ratio` of the band
/// when `want_strip` is set and the band is tall enough (else the strip is
/// suppressed and its rows go to the center). Uses the default sidebar width.
/// (Convenience used by tests; the live loop calls [`compute_full`].)
#[allow(dead_code)]
pub fn compute_with_strip(
    cols: usize,
    rows: usize,
    want_sidebar: bool,
    want_panel: bool,
    want_strip: bool,
    strip_ratio: f32,
) -> ChromeLayout {
    compute_full(
        cols,
        rows,
        want_sidebar,
        want_panel,
        false,
        PanelWidth::Normal,
        SIDEBAR_COLS,
        want_strip,
        strip_ratio,
        0,
        false,
    )
}

/// Compute the chrome cross reserving a bottom drawer of `drawer_rows` rows
/// (full-width or center-only) when the band can spare it. (Convenience used by
/// tests; the live loop calls [`compute_full`].)
#[allow(dead_code)]
pub fn compute_with_drawer(
    cols: usize,
    rows: usize,
    want_sidebar: bool,
    want_panel: bool,
    drawer_rows: usize,
    drawer_full_width: bool,
) -> ChromeLayout {
    compute_full(
        cols,
        rows,
        want_sidebar,
        want_panel,
        false,
        PanelWidth::Normal,
        SIDEBAR_COLS,
        false,
        0.0,
        drawer_rows,
        drawer_full_width,
    )
}

/// The full chrome-cross computation: explicit sidebar width *and* optional top
/// strip. `want_sidebar`/`want_panel` are the user's toggle state; each is
/// additionally suppressed when the screen is too narrow — except that
/// `panel_forced` (an explicit user un-hide on a small screen) overrides the
/// panel's threshold so it keeps its readable width, up to nearly the full
/// screen (the clamp below always leaves the center ≥ 1 column).
/// `panel_width` (cycled by the accordion's `e` key) widens the panel: `Half`
/// claims half the window, `Full` fills the whole band (sidebar suppressed).
/// `drawer_rows` (> 0) reserves a bottom drawer: `drawer_full_width` spans the
/// whole band bottom — sidebar/center/panel all shorten — while a center-only
/// drawer is carved from the bottom of the center column (a mirror of the top
/// strip). The drawer is suppressed when the band can't spare it while leaving
/// the columns a usable height.
#[allow(clippy::too_many_arguments)]
pub fn compute_full(
    cols: usize,
    rows: usize,
    want_sidebar: bool,
    want_panel: bool,
    panel_forced: bool,
    panel_width: PanelWidth,
    sidebar_cols: usize,
    want_strip: bool,
    strip_ratio: f32,
    drawer_rows: usize,
    drawer_full_width: bool,
) -> ChromeLayout {
    compute_full_bars(
        cols,
        rows,
        want_sidebar,
        want_panel,
        panel_forced,
        false,
        panel_width,
        sidebar_cols,
        want_strip,
        strip_ratio,
        drawer_rows,
        drawer_full_width,
        true,
        true,
    )
}

/// [`compute_full`] with explicit control over the top/bottom bars: pane
/// fullscreen can hide the masthead and/or statusbar (`want_masthead` /
/// `want_statusbar` = false), and the band below reclaims the freed row. Every
/// other caller keeps both bars via [`compute_full`].
///
/// `sidebar_forced` is the sidebar's twin of `panel_forced`: below
/// [`SIDEBAR_MIN_COLS`] it shows the full tree anyway. There is no room for two
/// forced surfaces on such a screen, so the panel steps aside while it is set.
/// At or above the threshold it changes nothing.
#[allow(clippy::too_many_arguments)]
pub fn compute_full_bars(
    cols: usize,
    rows: usize,
    want_sidebar: bool,
    want_panel: bool,
    panel_forced: bool,
    sidebar_forced: bool,
    panel_width: PanelWidth,
    sidebar_cols: usize,
    want_strip: bool,
    strip_ratio: f32,
    drawer_rows: usize,
    drawer_full_width: bool,
    want_masthead: bool,
    want_statusbar: bool,
) -> ChromeLayout {
    // A full-width panel claims the whole band — the sidebar steps aside. The
    // slim rail (width ≤ RAIL_COLS) is cheap, so it survives below the
    // auto-hide width threshold that the full panel honors.
    // Only a panel that is actually shown can claim the band: a Full width
    // left over on a hidden (toggled-off or auto-hidden) panel must not take
    // the sidebar down with it.
    let rail = sidebar_cols <= RAIL_COLS;
    let sidebar_overlay = want_sidebar && sidebar_forced && cols < SIDEBAR_MIN_COLS;
    let show_panel = want_panel && (cols >= PANEL_MIN_COLS || panel_forced) && !sidebar_overlay;
    let show_sidebar = want_sidebar
        && (rail || cols >= SIDEBAR_MIN_COLS || sidebar_overlay)
        && !(show_panel && panel_width == PanelWidth::Full);

    // The top/bottom bars are normally always up (1 row each). Pane fullscreen
    // can drop either — a 0-row bar collapses cleanly and the band below
    // reclaims the row (every downstream `y`/`rows` derives from these).
    let masthead = Rect {
        x: 0,
        y: 0,
        cols,
        rows: if want_masthead {
            MASTHEAD_ROWS.min(rows)
        } else {
            0
        },
    };
    let status_rows = if want_statusbar {
        rows.saturating_sub(masthead.rows).min(STATUSBAR_ROWS)
    } else {
        0
    };
    let status_y = rows.saturating_sub(status_rows);
    let statusbar = Rect {
        x: 0,
        y: status_y,
        cols,
        rows: status_rows,
    };

    // A 1-row horizontal divider caps the columns directly below the masthead
    // (skipped on terminals too short to spare a row).
    let divider_rows = rows.saturating_sub(masthead.rows + statusbar.rows).min(1);
    let divider = Rect {
        x: 0,
        y: masthead.rows,
        cols,
        rows: divider_rows,
    };

    // The band below the divider: sidebar, panel, strip, and center all live
    // here, with the column tops aligned at `band_y`.
    let band_y = masthead.rows + divider_rows;
    let band_rows = rows.saturating_sub(band_y + statusbar.rows);

    // A full-width bottom drawer claims a horizontal slice of the band bottom
    // (its own 1-row divider + `drawer_rows`) before the columns lay out, so
    // sidebar/center/panel all shorten together. Suppressed when the band can't
    // spare it while leaving the columns ≥ STRIP_MIN_ROWS. A center-only drawer
    // (`!drawer_full_width`) leaves the full band to the columns and is carved
    // from the center column further down.
    let full_drawer_rows =
        if drawer_rows > 0 && drawer_full_width && band_rows >= drawer_rows + 1 + STRIP_MIN_ROWS {
            drawer_rows
        } else {
            0
        };
    let drawer_reserve = if full_drawer_rows > 0 {
        full_drawer_rows + 1
    } else {
        0
    };
    // Rows available to the columns (sidebar / center / panel) after the
    // full-width drawer slice, if any.
    let col_rows = band_rows.saturating_sub(drawer_reserve);

    // Clamp the surface widths so the center keeps ≥ 1 column after the
    // 1-col separators between sidebar|center and center|panel are reserved.
    // Bound restored or otherwise stale widths to the available terminal
    // columns before the shrink loop. Fine nudges and drags are clamped too,
    // but persisted values can come from older builds or manual edits.
    let mut left = if show_sidebar {
        // The full panel floors at SIDEBAR_MIN_WIDTH; the rail keeps its slim
        // RAIL_COLS (the user-facing nudge min is enforced before storage).
        sidebar_cols
            .max(if rail { RAIL_COLS } else { SIDEBAR_MIN_WIDTH })
            .min(cols)
    } else {
        0
    };
    let mut right = if show_panel {
        match panel_width {
            // Resting reading width (config/drag override, else the default).
            PanelWidth::Normal => panel_normal_cols(),
            // The configured fraction of the window (default half), never
            // below the resting width on a small screen.
            PanelWidth::Half => {
                ((cols as f32 * panel_half_ratio()) as usize).max(panel_normal_cols())
            }
            // The whole band: ask for everything and let the clamp below trade
            // it back to leave the center its mandatory single column.
            PanelWidth::Full => cols.saturating_sub(2),
        }
    } else {
        0
    };
    let over_budget = |l: usize, r: usize| {
        l.checked_add(r)
            .and_then(|used| used.checked_add(usize::from(l > 0)))
            .and_then(|used| used.checked_add(usize::from(r > 0)))
            .and_then(|used| used.checked_add(1)) // + min center
            .is_none_or(|used| used > cols)
    };
    while over_budget(left, right) && (left > 0 || right > 0) {
        if right >= left && right > 0 {
            right = right.saturating_sub(1);
        } else if left > 0 {
            left = left.saturating_sub(1);
        } else {
            break;
        }
    }
    let sep_left_w = usize::from(left > 0);
    let sep_right_w = usize::from(right > 0);

    let sidebar = (left > 0).then_some(Rect {
        x: 0,
        y: band_y,
        cols: left,
        rows: col_rows,
    });
    let sep_left = (left > 0).then_some(left);
    let panel_x = cols.saturating_sub(right);
    let panel = (right > 0).then_some(Rect {
        x: panel_x,
        y: band_y,
        cols: right,
        rows: col_rows,
    });
    let sep_right = (right > 0).then_some(panel_x.saturating_sub(1));

    let center_x = left + sep_left_w;
    let center_cols = cols.saturating_sub(left + sep_left_w + sep_right_w + right);

    // The center column's tab bar sits directly below the divider, level with
    // the sidebar header and the panel switcher.
    let tabs_rows = col_rows.min(1);
    let center_tabs = Rect {
        x: center_x,
        y: band_y,
        cols: center_cols,
        rows: tabs_rows,
    };

    // Carve a top strip out of the center column when wanted and the band can
    // spare the rows (strip ≥ STRIP_MIN_ROWS while leaving center ≥ STRIP_MIN_ROWS).
    let column_rows = col_rows.saturating_sub(tabs_rows);
    let strip_rows = if want_strip {
        let r = (column_rows as f32 * strip_ratio.clamp(0.0, 0.9)).round() as usize;
        let r = r.max(STRIP_MIN_ROWS);
        if column_rows >= r + STRIP_MIN_ROWS {
            r
        } else {
            0
        }
    } else {
        0
    };

    let strip = (strip_rows > 0).then_some(Rect {
        x: center_x,
        y: band_y + tabs_rows,
        cols: center_cols,
        rows: strip_rows,
    });
    let mut center = Rect {
        x: center_x,
        y: band_y + tabs_rows + strip_rows,
        cols: center_cols,
        rows: col_rows.saturating_sub(tabs_rows + strip_rows),
    };

    // The bottom drawer. Full-width: the slice reserved up front below the
    // columns, spanning the whole width. Center-only: carved from the bottom of
    // the center column here (its own 1-row divider + `drawer_rows`), suppressed
    // when the center can't spare it while keeping ≥ STRIP_MIN_ROWS.
    let (drawer, drawer_divider) = if full_drawer_rows > 0 {
        let div_y = band_y + col_rows;
        (
            Some(Rect {
                x: 0,
                y: div_y + 1,
                cols,
                rows: full_drawer_rows,
            }),
            Some(Rect {
                x: 0,
                y: div_y,
                cols,
                rows: 1,
            }),
        )
    } else if drawer_rows > 0
        && !drawer_full_width
        && center.rows >= drawer_rows + 1 + STRIP_MIN_ROWS
    {
        center.rows -= drawer_rows + 1;
        let div_y = center.y + center.rows;
        (
            Some(Rect {
                x: center_x,
                y: div_y + 1,
                cols: center_cols,
                rows: drawer_rows,
            }),
            Some(Rect {
                x: center_x,
                y: div_y,
                cols: center_cols,
                rows: 1,
            }),
        )
    } else {
        (None, None)
    };

    ChromeLayout {
        masthead,
        divider,
        statusbar,
        sidebar,
        panel,
        sep_left,
        sep_right,
        center_tabs,
        strip,
        center,
        drawer,
        drawer_divider,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_screen_shows_both_surfaces_and_center_fills_the_gap() {
        let l = compute(160, 40, true, true);
        assert_eq!(
            l.masthead,
            Rect {
                x: 0,
                y: 0,
                cols: 160,
                rows: 1
            }
        );
        assert_eq!(l.statusbar.y, 39);
        // A 1-row divider caps the columns just under the masthead.
        assert_eq!(
            l.divider,
            Rect {
                x: 0,
                y: 1,
                cols: 160,
                rows: 1
            }
        );
        let sb = l.sidebar.unwrap();
        let pn = l.panel.unwrap();
        assert_eq!(sb.cols, SIDEBAR_COLS);
        assert_eq!(pn.cols, PANEL_COLS);
        // All three column tops align directly below the divider (the center
        // column opens with its tab bar; panes start one row lower).
        assert_eq!(sb.y, 2);
        assert_eq!(pn.y, 2);
        assert_eq!(l.center_tabs.y, 2);
        assert_eq!(l.center.y, 3);
        // Separators sit between the columns; everything tiles the width with
        // a 1-col gutter each side of the center.
        assert_eq!(l.sep_left, Some(SIDEBAR_COLS));
        assert_eq!(l.sep_right, Some(160 - PANEL_COLS - 1));
        assert_eq!(sb.cols + 1 + l.center.cols + 1 + pn.cols, 160);
        assert_eq!(l.center.x, SIDEBAR_COLS + 1);
        assert_eq!(pn.x, 160 - PANEL_COLS);
        assert_eq!(l.center.rows, 36);
    }

    /// Save/restore the process-global sidebar width atomics so these tests
    /// are safe under any runner (nextest forks per test; `cargo test` does
    /// not). Restores on drop, including on panic.
    struct SidebarCfgGuard {
        cols: usize,
        pct: usize,
        window: usize,
    }

    impl SidebarCfgGuard {
        fn take() -> Self {
            use std::sync::atomic::Ordering;
            Self {
                cols: SIDEBAR_NORMAL_COLS.load(Ordering::Relaxed),
                pct: SIDEBAR_WIDE_PCT.load(Ordering::Relaxed),
                window: WINDOW_COLS.load(Ordering::Relaxed),
            }
        }
    }

    impl Drop for SidebarCfgGuard {
        fn drop(&mut self) {
            use std::sync::atomic::Ordering;
            SIDEBAR_NORMAL_COLS.store(self.cols, Ordering::Relaxed);
            SIDEBAR_WIDE_PCT.store(self.pct, Ordering::Relaxed);
            WINDOW_COLS.store(self.window, Ordering::Relaxed);
        }
    }

    #[test]
    fn sidebar_max_width_tracks_the_window_and_falls_back() {
        let _env = crate::testenv::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _g = SidebarCfgGuard::take();
        // Before the loop publishes a width, the fixed cap stands.
        set_window_cols(0);
        assert_eq!(sidebar_max_width(), SIDEBAR_MAX_WIDTH);
        // Once it does, the ceiling is ~half the window — the same ceiling the
        // Wide expand reaches, so the nudge/drag no longer stops short at 48.
        set_window_cols(200);
        assert_eq!(sidebar_max_width(), 100);
        assert!(sidebar_max_width() > SIDEBAR_MAX_WIDTH);
        // A narrow window shrinks the ceiling with it, but never below the floor.
        set_window_cols(100);
        assert_eq!(sidebar_max_width(), 50);
        set_window_cols(10);
        assert_eq!(sidebar_max_width(), SIDEBAR_MIN_WIDTH);
    }

    #[test]
    fn sidebar_width_cfg_clamps_and_defaults() {
        let _env = crate::testenv::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _g = SidebarCfgGuard::take();
        // Unset restores the built-ins.
        set_sidebar_width_cfg(None, None);
        assert_eq!(sidebar_default_cols(), SIDEBAR_COLS);
        assert!((sidebar_wide_ratio() - 0.5).abs() < f32::EPSILON);
        // In-range values pass through.
        set_sidebar_width_cfg(Some(40), Some(0.7));
        assert_eq!(sidebar_default_cols(), 40);
        assert!((sidebar_wide_ratio() - 0.7).abs() < 0.01);
        // Out-of-range values clamp rather than being rejected.
        set_sidebar_width_cfg(Some(2), Some(0.05));
        assert_eq!(sidebar_default_cols(), SIDEBAR_MIN_WIDTH);
        assert!((sidebar_wide_ratio() - 0.2).abs() < 0.01);
        set_sidebar_width_cfg(Some(9_999), Some(5.0));
        assert_eq!(sidebar_default_cols(), 200);
        assert!((sidebar_wide_ratio() - 0.9).abs() < 0.01);
    }

    #[test]
    fn configured_sidebar_width_reaches_the_layout() {
        let _env = crate::testenv::ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _g = SidebarCfgGuard::take();
        set_sidebar_width_cfg(Some(40), None);
        // `compute_with_width` takes the resolved width, so feed it what the
        // loop's `effective_cols` would: the config default, no user nudge.
        let l = compute_with_width(160, 40, true, true, sidebar_default_cols());
        assert_eq!(l.sidebar.unwrap().cols, 40);
        assert_eq!(l.sep_left, Some(40));
    }

    #[test]
    fn wide_sidebar_exceeds_the_fine_nudge_cap_and_keeps_the_center() {
        // The Wide expand (`e`) passes ~half the window as the sidebar width;
        // it must not be capped at SIDEBAR_MAX_WIDTH, yet the center keeps ≥ 1
        // column and the panel still tiles the remaining width.
        let l = compute_with_width(160, 40, true, true, 80);
        let sb = l.sidebar.unwrap();
        assert!(
            sb.cols > SIDEBAR_MAX_WIDTH,
            "wide sidebar should exceed the fine-nudge cap: {}",
            sb.cols
        );
        assert_eq!(sb.cols, 80);
        assert!(l.center.cols >= 1, "center keeps its mandatory column");
        let pn = l.panel.unwrap();
        assert_eq!(sb.cols + 1 + l.center.cols + 1 + pn.cols, 160);
    }

    #[test]
    fn center_tabs_sit_below_the_divider_spanning_the_center() {
        let l = compute(160, 40, true, true);
        let stats = l.masthead_stats_row();
        assert_eq!((stats.y, stats.rows), (0, 1));
        assert_eq!(stats.cols, 160);
        // The tab bar tops the center column, level with the other headers.
        assert_eq!(l.center_tabs.y, 2);
        assert_eq!(l.center_tabs.rows, 1);
        assert_eq!(l.center_tabs.x, l.center.x);
        assert_eq!(l.center_tabs.cols, l.center.cols);
        assert_eq!(l.center.y, 3, "panes start below the tab bar");
    }

    #[test]
    fn panel_width_cycle_normal_half_full() {
        let resting = compute_full(
            160,
            40,
            true,
            true,
            false,
            PanelWidth::Normal,
            SIDEBAR_COLS,
            false,
            0.0,
            0,
            false,
        );
        let half = compute_full(
            160,
            40,
            true,
            true,
            false,
            PanelWidth::Half,
            SIDEBAR_COLS,
            false,
            0.0,
            0,
            false,
        );
        let full = compute_full(
            160,
            40,
            true,
            true,
            false,
            PanelWidth::Full,
            SIDEBAR_COLS,
            false,
            0.0,
            0,
            false,
        );
        assert_eq!(resting.panel.unwrap().cols, PANEL_COLS);
        // Half claims ~half the window (≥ resting), center stays alive.
        assert!(half.panel.unwrap().cols >= 160 / 2);
        assert!(half.center.cols >= 1);
        // Full fills the band: the sidebar steps aside and the panel takes
        // nearly everything, leaving the center its mandatory single column.
        assert!(full.sidebar.is_none(), "full-width panel hides the sidebar");
        assert!(full.panel.unwrap().cols >= 160 - 4);
        assert!(full.center.cols >= 1);
        // On a small forced screen the clamp still leaves a live center.
        let tiny = compute_full(
            60,
            20,
            false,
            true,
            true,
            PanelWidth::Half,
            SIDEBAR_COLS,
            false,
            0.0,
            0,
            false,
        );
        assert!(tiny.panel.unwrap().cols >= PANEL_COLS);
        assert!(tiny.center.cols >= 1);
    }

    #[test]
    fn hidden_full_width_panel_does_not_hide_the_sidebar() {
        let full = |cols, want_panel| {
            compute_full(
                cols,
                40,
                true,
                want_panel,
                false,
                PanelWidth::Full,
                SIDEBAR_COLS,
                false,
                0.0,
                0,
                false,
            )
        };
        // Panel toggled off while its accordion width is still Full.
        let off = full(160, false);
        assert!(off.panel.is_none());
        assert_eq!(off.sidebar.map(|r| r.cols), Some(SIDEBAR_COLS));
        // Panel auto-hidden by the width threshold (90 < PANEL_MIN_COLS).
        let narrow = full(90, true);
        assert!(narrow.panel.is_none());
        assert_eq!(narrow.sidebar.map(|r| r.cols), Some(SIDEBAR_COLS));
        // A shown Full panel still claims the band.
        assert!(full(160, true).sidebar.is_none());
    }

    #[test]
    fn repeated_layout_compute_preserves_panel_and_tab_strip_geometry() {
        let first = compute(160, 40, true, true);
        let second = compute(160, 40, true, true);

        assert_eq!(first.panel.unwrap().cols, PANEL_COLS);
        assert_eq!(second.panel.unwrap().cols, PANEL_COLS);
        assert_eq!(first.center, second.center);
        assert_eq!(first.center_tabs, second.center_tabs);
    }

    #[test]
    fn masthead_clamps_on_tiny_heights() {
        // rows=1: the masthead takes the only row; the statusbar must not
        // overlap it or the first frame flashes the wrong content on tiny PTYs.
        let l = compute(160, 1, true, true);
        assert_eq!(l.masthead.rows, 1);
        assert_eq!(l.statusbar.rows, 0);
        assert_eq!(l.divider.rows, 0);
        assert_eq!(l.center_tabs.rows, 0);
        assert_eq!(l.center.rows, 0);

        // rows=2: masthead + statusbar; the band (and center) is empty but
        // never negative.
        let l = compute(160, 2, true, true);
        assert_eq!(l.masthead.rows, 1);
        assert_eq!(l.statusbar.rows, 1);
        assert_eq!(l.statusbar.y, 1);
        assert_eq!(l.divider.rows, 0);
        assert_eq!(l.center.rows, 0);
    }

    #[test]
    fn tiny_layout_rects_do_not_overlap_when_they_have_area() {
        fn overlaps(a: Rect, b: Rect) -> bool {
            a.cols > 0
                && a.rows > 0
                && b.cols > 0
                && b.rows > 0
                && a.x < b.x + b.cols
                && b.x < a.x + a.cols
                && a.y < b.y + b.rows
                && b.y < a.y + a.rows
        }

        // Sweep across heights and both drawer widths so the drawer/divider
        // rects never collide with the rest of the cross at tiny sizes.
        for rows in 0..=12 {
            for (drawer_rows, full) in [(0, false), (3, true), (3, false), (8, true)] {
                let l = compute_with_drawer(24, rows, true, true, drawer_rows, full);
                let named = [
                    ("masthead", Some(l.masthead)),
                    ("divider", Some(l.divider)),
                    ("statusbar", Some(l.statusbar)),
                    ("tabs", Some(l.center_tabs)),
                    ("center", Some(l.center)),
                    ("sidebar", l.sidebar),
                    ("panel", l.panel),
                    ("drawer", l.drawer),
                    ("drawer_divider", l.drawer_divider),
                ];
                for (i, (an, a)) in named.iter().enumerate() {
                    for (bn, b) in named.iter().skip(i + 1) {
                        if let (Some(a), Some(b)) = (a, b) {
                            assert!(
                                !overlaps(*a, *b),
                                "{an} overlaps {bn} at rows={rows} drawer={drawer_rows} full={full}: {l:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn narrow_screen_auto_hides_panel_then_sidebar() {
        // 90 cols: below the panel threshold (100) but above sidebar (76).
        let l = compute(90, 40, true, true);
        assert!(l.panel.is_none(), "panel should auto-hide under 100 cols");
        assert!(l.sidebar.is_some(), "sidebar still shown at 90 cols");

        // 70 cols: both auto-hide; no separators, center spans full width.
        let l = compute(70, 40, true, true);
        assert!(l.panel.is_none());
        assert!(l.sidebar.is_none());
        assert_eq!(l.sep_left, None);
        assert_eq!(l.sep_right, None);
        assert_eq!(l.center.cols, 70);
        assert_eq!(l.center.x, 0);
    }

    #[test]
    fn toggled_off_surfaces_are_absent_even_when_wide() {
        let l = compute(200, 40, false, false);
        assert!(l.sidebar.is_none());
        assert!(l.panel.is_none());
        assert_eq!(l.center.cols, 200);
    }

    #[test]
    fn strip_reserves_top_rows_of_the_band_and_shrinks_center() {
        // 40 rows: the center column below the tab bar is 36 rows
        // (masthead 1 + divider 1 + tab bar 1 + statusbar 1). 20% → 7.
        let l = compute_with_strip(160, 40, true, true, true, 0.2);
        let strip = l.strip.expect("strip visible");
        assert_eq!(strip.y, 3, "strip sits directly below the tab bar");
        assert_eq!(strip.x, l.center.x, "strip spans the center columns");
        assert_eq!(strip.cols, l.center.cols);
        // Strip + center exactly tile the column (no gap/overlap).
        assert_eq!(strip.rows + l.center.rows, 36);
        assert_eq!(l.center.y, strip.y + strip.rows);
        assert_eq!(strip.rows, 7); // round(36 * 0.2)
    }

    #[test]
    fn strip_absent_when_not_wanted() {
        let l = compute_with_strip(160, 40, true, true, false, 0.2);
        assert!(l.strip.is_none());
        assert_eq!(l.center.y, 3);
        assert_eq!(l.center.rows, 36);
    }

    #[test]
    fn full_width_drawer_reserves_band_bottom_and_shrinks_all_columns() {
        // 40 rows: band is 38 (masthead 1 + statusbar 1). A 10-row full-width
        // drawer + its 1-row divider claim 11 rows from the band bottom; the
        // sidebar, panel, and center all shorten by the same amount.
        let l = compute_with_drawer(160, 40, true, true, 10, true);
        let drawer = l.drawer.expect("drawer visible");
        let div = l.drawer_divider.expect("divider visible");
        assert_eq!(drawer.x, 0);
        assert_eq!(drawer.cols, 160, "full-width drawer spans the terminal");
        assert_eq!(drawer.rows, 10);
        // Drawer sits flush above the statusbar; divider directly above it.
        assert_eq!(drawer.y + drawer.rows, l.statusbar.y);
        assert_eq!(div.y + div.rows, drawer.y);
        assert_eq!(div.cols, 160);
        // All three columns end at the divider — they shorten together.
        let sb = l.sidebar.unwrap();
        let pn = l.panel.unwrap();
        assert_eq!(sb.y + sb.rows, div.y);
        assert_eq!(pn.y + pn.rows, div.y);
        assert_eq!(l.center.y + l.center.rows, div.y);
    }

    #[test]
    fn center_only_drawer_shrinks_only_center() {
        // The sidebar and panel keep their full band height; only the center
        // column gives up rows to the drawer (a mirror of the top strip).
        let full_band = compute(160, 40, true, true);
        let l = compute_with_drawer(160, 40, true, true, 10, false);
        let drawer = l.drawer.expect("drawer visible");
        let div = l.drawer_divider.expect("divider visible");
        assert_eq!(drawer.x, l.center.x, "center-only drawer spans the center");
        assert_eq!(drawer.cols, l.center.cols);
        assert_eq!(drawer.rows, 10);
        // Sidebar/panel keep full height; center shortened by drawer + divider.
        assert_eq!(l.sidebar.unwrap().rows, full_band.sidebar.unwrap().rows);
        assert_eq!(l.panel.unwrap().rows, full_band.panel.unwrap().rows);
        assert_eq!(l.center.rows, full_band.center.rows - 11);
        assert_eq!(l.center.y + l.center.rows, div.y);
        assert_eq!(div.y + div.rows, drawer.y);
        assert_eq!(drawer.y + drawer.rows, l.statusbar.y);
    }

    #[test]
    fn drawer_suppressed_when_band_too_short() {
        // A short band can't give the drawer its rows and keep the columns
        // alive: the drawer is dropped rather than overlapping.
        let l = compute_with_drawer(160, 6, true, true, 10, true);
        assert!(l.drawer.is_none());
        assert!(l.drawer_divider.is_none());
        assert!(l.center.rows >= 1);
        let l = compute_with_drawer(160, 6, true, true, 10, false);
        assert!(l.drawer.is_none());
        assert!(l.center.rows >= 1);
    }

    #[test]
    fn drawer_absent_when_zero_rows() {
        let l = compute_with_drawer(160, 40, true, true, 0, true);
        assert!(l.drawer.is_none());
        assert!(l.drawer_divider.is_none());
        assert_eq!(l.center.rows, 36);
    }

    #[test]
    fn strip_suppressed_when_band_too_short() {
        // Tiny band: can't give the strip its min rows and keep the center alive.
        let l = compute_with_strip(160, 6, true, true, true, 0.5);
        assert!(l.strip.is_none(), "strip suppressed in a short band");
        assert!(l.center.rows >= 1);
    }

    #[test]
    fn strip_clamps_to_min_rows_for_small_ratios() {
        // A tiny ratio still yields at least STRIP_MIN_ROWS when the band allows.
        let l = compute_with_strip(160, 40, true, true, true, 0.01);
        assert_eq!(l.strip.unwrap().rows, STRIP_MIN_ROWS);
    }

    #[test]
    fn center_keeps_at_least_one_column_when_squeezed() {
        // Pathologically narrow but with both wanted (thresholds bypassed by
        // forcing): the clamp must never produce a zero/negative center.
        let l = compute(SIDEBAR_MIN_COLS, 10, true, true);
        assert!(l.center.cols >= 1);
        let used = l.sidebar.map(|r| r.cols).unwrap_or(0)
            + usize::from(l.sep_left.is_some())
            + l.center.cols
            + usize::from(l.sep_right.is_some())
            + l.panel.map(|r| r.cols).unwrap_or(0);
        assert_eq!(used, SIDEBAR_MIN_COLS);
    }

    #[test]
    fn rail_width_is_not_floored_to_the_full_panel_minimum() {
        // The slim rail keeps RAIL_COLS; only the full panel floors at
        // SIDEBAR_MIN_WIDTH.
        let l = compute_full(
            160,
            40,
            true,
            false,
            false,
            PanelWidth::Normal,
            RAIL_COLS,
            false,
            0.0,
            0,
            false,
        );
        assert_eq!(l.sidebar.unwrap().cols, RAIL_COLS);
    }

    #[test]
    fn rail_survives_below_the_sidebar_width_threshold() {
        // The full panel auto-hides under SIDEBAR_MIN_COLS; the cheap rail does
        // not, so ambient activity stays visible on narrow terminals.
        let narrow = SIDEBAR_MIN_COLS - 1;
        let full = compute_full(
            narrow,
            20,
            true,
            false,
            false,
            PanelWidth::Normal,
            SIDEBAR_COLS,
            false,
            0.0,
            0,
            false,
        );
        assert!(full.sidebar.is_none(), "full panel hides when narrow");
        let rail = compute_full(
            narrow,
            20,
            true,
            false,
            false,
            PanelWidth::Normal,
            RAIL_COLS,
            false,
            0.0,
            0,
            false,
        );
        assert_eq!(
            rail.sidebar.map(|r| r.cols),
            Some(RAIL_COLS),
            "rail stays visible when narrow"
        );
    }

    /// A forced sidebar shows below the threshold at its readable width, even
    /// over a forced full-width panel, and is a no-op on a wide screen.
    #[test]
    fn forced_sidebar_shows_on_a_phone_and_the_panel_steps_aside() {
        let at = |cols: usize, forced: bool| {
            compute_full_bars(
                cols,
                25,
                true,
                true,
                true,
                forced,
                PanelWidth::Full,
                SIDEBAR_COLS,
                false,
                0.0,
                0,
                false,
                true,
                true,
            )
        };
        let phone = at(45, true);
        assert_eq!(phone.sidebar.map(|r| r.cols), Some(SIDEBAR_COLS));
        assert!(phone.panel.is_none());
        assert_eq!(SIDEBAR_COLS + 1 + phone.center.cols, 45);

        // Narrower than the sidebar itself: the center keeps its one column.
        let tiny = at(MIN_TERMINAL_COLS, true);
        assert_eq!(tiny.center.cols, 1);
        assert!(tiny.sidebar.is_some());

        assert!(at(45, false).sidebar.is_none());
        assert_eq!(at(160, true), at(160, false));
    }

    /// `compute_full_bars` with both bars kept must be identical to `compute`.
    #[test]
    fn compute_full_bars_keeps_both_bars_by_default() {
        let plain = compute(160, 40, true, true);
        let bars = compute_full_bars(
            160,
            40,
            true,
            true,
            false,
            false,
            PanelWidth::Normal,
            SIDEBAR_COLS,
            false,
            0.0,
            0,
            false,
            true,
            true,
        );
        assert_eq!(plain, bars);
    }

    #[test]
    fn hiding_masthead_reclaims_the_top_row_for_the_band() {
        let full = compute_full_bars(
            160,
            40,
            false,
            false,
            false,
            false,
            PanelWidth::Normal,
            SIDEBAR_COLS,
            false,
            0.0,
            0,
            false,
            false,
            true,
        );
        // No masthead and no divider under it; the column band starts at row 0.
        assert_eq!(full.masthead.rows, 0);
        assert_eq!(full.divider.y, 0);
        // Statusbar still pinned to the bottom row.
        assert_eq!(full.statusbar.rows, 1);
        assert_eq!(full.statusbar.y, 39);
        // Everything shifts up one row; the center gains the masthead's row
        // (37 rows vs the usual 36, starting one row higher).
        assert_eq!(full.center.y, 2);
        assert_eq!(full.center.rows, 37);
    }

    #[test]
    fn hiding_statusbar_reclaims_the_bottom_row_for_the_band() {
        let full = compute_full_bars(
            160,
            40,
            false,
            false,
            false,
            false,
            PanelWidth::Normal,
            SIDEBAR_COLS,
            false,
            0.0,
            0,
            false,
            true,
            false,
        );
        assert_eq!(full.statusbar.rows, 0);
        assert_eq!(full.masthead.rows, 1);
        // The center now runs to the last row (no statusbar underneath).
        assert_eq!(full.center.y + full.center.rows, 40);
    }

    #[test]
    fn hiding_both_bars_gives_the_band_the_whole_height() {
        let full = compute_full_bars(
            160,
            40,
            false,
            false,
            false,
            false,
            PanelWidth::Normal,
            SIDEBAR_COLS,
            false,
            0.0,
            0,
            false,
            false,
            false,
        );
        assert_eq!(full.masthead.rows, 0);
        assert_eq!(full.statusbar.rows, 0);
        // Divider caps the columns at the very top; center runs to the last row.
        assert_eq!(full.divider.y, 0);
        assert_eq!(full.center.y + full.center.rows, 40);
    }

    #[test]
    fn sidebar_mode_cycles_full_rail_hidden() {
        assert_eq!(SidebarMode::Full.cycle(), SidebarMode::Rail);
        assert_eq!(SidebarMode::Rail.cycle(), SidebarMode::Hidden);
        assert_eq!(SidebarMode::Hidden.cycle(), SidebarMode::Full);
        // Keys round-trip for persistence.
        for m in [SidebarMode::Full, SidebarMode::Rail, SidebarMode::Hidden] {
            assert_eq!(SidebarMode::from_key(m.as_key()), m);
        }
    }
}
