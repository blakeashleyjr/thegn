//! Geometry of the app-chrome surfaces: the help, keymap, settings and
//! notification-inbox boxes, and the toast stack.
//!
//! Pure functions of the window and the scale, in physical px. The sizes are
//! logical constants here (this module is outside the "no literals in the
//! view" scan on purpose: it is the one place the surfaces' numbers live, and
//! the view only ever reads rectangles from it). Every rectangle is inside the
//! window and the pieces of one box never overlap, for any window size,
//! including none (a property sweep in the tests).

use thegn_gfx::Rect;

/// Which box.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// The help pages.
    Help,
    /// The settings.
    Settings,
    /// The key-binding viewer.
    Keymap,
    /// The notification inbox.
    Inbox,
    /// The diff and git operations.
    Diff,
    /// Pull request details.
    PullRequest,
    /// Checks and logs.
    Checks,
    /// Merge/PR queues and issues.
    Queues,
    /// Account usage.
    Usage,
    /// Service and client monitoring.
    Monitor,
    /// Monthly calendar and world clocks.
    Calendar,
    /// Agent pipeline board.
    Pipeline,
    /// Active share endpoints.
    Shares,
    /// Account, bundle and identity picker.
    Bindings,
    /// Global content search and replacement.
    Search,
    /// Daemon launch catalog picker.
    Launch,
    /// The theme builder.
    ThemeBuilder,
    /// Guided setup walkthrough.
    SetupWizard,
    /// The seat-local now-playing panel.
    Media,
    /// A recorded GUI session, replayed.
    Replay,
    /// The plugin app gallery.
    Gallery,
}

impl Kind {
    /// The box's logical size `(w, h)`.
    fn logical(self) -> (f32, f32) {
        match self {
            Self::Help => (920.0, 680.0),
            Self::Settings => (680.0, 560.0),
            Self::Keymap => (820.0, 640.0),
            Self::Inbox => (560.0, 560.0),
            Self::Diff => (1320.0, 840.0),
            Self::PullRequest => (1040.0, 760.0),
            Self::Checks => (1080.0, 760.0),
            Self::Queues => (980.0, 760.0),
            Self::Pipeline | Self::Shares => (980.0, 760.0),
            Self::Usage => (
                crate::ui::tokens::size::USAGE_W,
                crate::ui::tokens::size::USAGE_H,
            ),
            Self::Monitor => (
                crate::ui::tokens::size::MONITOR_W,
                crate::ui::tokens::size::MONITOR_H,
            ),
            Self::Calendar => (920.0, 680.0),
            Self::Bindings => (
                crate::ui::tokens::size::BINDINGS_W,
                crate::ui::tokens::size::BINDINGS_H,
            ),
            Self::Search => (
                crate::ui::tokens::size::SEARCH_W,
                crate::ui::tokens::size::SEARCH_H,
            ),
            Self::Launch => (760.0, 620.0),
            Self::ThemeBuilder => (760.0, 640.0),
            Self::SetupWizard => (720.0, 540.0),
            Self::Media => (680.0, 520.0),
            Self::Replay => (900.0, 640.0),
            Self::Gallery => (1120.0, 720.0),
        }
    }
}

/// Logical gap kept between a box and the window's edge.
const MARGIN: f32 = 16.0;
/// Logical title band.
const HEADER_H: f32 = 48.0;
/// Logical search row.
const SEARCH_H: f32 = 40.0;
/// Logical tab strip.
const TABS_H: f32 = 36.0;
/// Logical hint footer.
const FOOTER_H: f32 = 28.0;
/// Logical inner padding.
const PAD: f32 = 16.0;
/// Logical width of the help's contents column.
const LIST_W: f32 = 260.0;
/// Logical width of one settings tab.
const TAB_W: f32 = 112.0;
/// Logical width of an inbox header action.
const ACTION_W: f32 = 112.0;
/// Logical side of the close button.
const CLOSE: f32 = 28.0;
/// Logical width the inbox's title keeps in the header, so its two actions
/// never overlap it.
const INBOX_TITLE_W: f32 = 140.0;

/// Logical height of a help-contents or keymap row.
pub const LIST_ROW_H: f32 = 32.0;
/// Logical height of a row with a title and a caption under it (the account
/// picker's): both lines of type plus air, for every scale.
pub const TWO_LINE_ROW_H: f32 = 44.0;
/// Logical height of the picker's error line above its list.
pub const PICKER_ERROR_H: f32 = 22.0;
/// Logical height of a settings row.
pub const SETTING_ROW_H: f32 = 64.0;
/// Logical height of a theme row.
pub const THEME_ROW_H: f32 = 40.0;
/// Logical height of an inbox row.
pub const INBOX_ROW_H: f32 = 56.0;

/// The pieces of one box.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Geom {
    /// The whole box.
    pub panel: Rect,
    /// The title band.
    pub header: Rect,
    /// The close button.
    pub close: Rect,
    /// Header actions (the inbox's), right to left of the title.
    pub actions: Vec<Rect>,
    /// The search row (empty when the box has none).
    pub search: Rect,
    /// The settings' tab strip, one rect per tab (empty for other boxes).
    pub tabs: Vec<Rect>,
    /// The help's contents column (empty for other boxes).
    pub list: Rect,
    /// The main area.
    pub body: Rect,
    /// The hint line at the bottom.
    pub footer: Rect,
}

/// `v` rounded to a whole pixel.
fn snap(v: f32) -> f32 {
    v.round()
}

/// The box of `kind` in `window` at `scale`.
pub fn geom(kind: Kind, window: Rect, scale: f32, tabs: usize) -> Geom {
    geom_fit(kind, window, scale, tabs, None)
}

/// The shortest a box sized to its content is, logical px.
pub const FIT_MIN_H: f32 = 340.0;

/// The logical height a box needs for a body of `body_h` logical px: the
/// header, the footer and a little air around the body.
pub fn fit_height(body_h: f32) -> f32 {
    HEADER_H + FOOTER_H + body_h + PAD + PAD
}

/// [`geom`] for a box whose height follows its content: `fit_h` (logical px,
/// see [`fit_height`]) clamped between [`FIT_MIN_H`] and the kind's own height.
pub fn geom_fit(kind: Kind, window: Rect, scale: f32, tabs: usize, fit_h: Option<f32>) -> Geom {
    let s = scale.max(0.0);
    let (lw, lh) = kind.logical();
    let lh = fit_h.map_or(lh, |h| h.clamp(FIT_MIN_H.min(lh), lh));
    let margin = snap(MARGIN * s);
    let w = snap((lw * s).min((window.w - 2.0 * margin).max(0.0)));
    let h = snap((lh * s).min((window.h - 2.0 * margin).max(0.0)));
    let x = snap(window.x + (window.w - w) / 2.0);
    let y = snap(window.y + (window.h - h) / 2.0);
    let panel = Rect::new(x, y, w, h);
    let pad = snap(PAD * s);

    let header_h = snap(HEADER_H * s).min(h);
    let header = Rect::new(x, y, w, header_h);
    let side = snap(CLOSE * s).min(header_h).min(w);
    let close = Rect::new(
        (x + w - side - (header_h - side) / 2.0).max(x),
        y + (header_h - side) / 2.0,
        side,
        side,
    );

    let footer_h = snap(FOOTER_H * s).min((h - header_h).max(0.0));
    let footer = Rect::new(x, y + h - footer_h, w, footer_h);
    let mut top = y + header_h;
    let inner_w = (w - 2.0 * pad).max(0.0);

    let mut g = Geom {
        panel,
        header,
        close,
        footer,
        ..Geom::default()
    };
    let room = |top: f32, want: f32| want.min((footer.y - top).max(0.0));

    match kind {
        Kind::Help | Kind::Keymap | Kind::Checks | Kind::Bindings | Kind::Search | Kind::Launch => {
            let sh = room(top, snap(SEARCH_H * s));
            g.search = Rect::new(x + pad, top, inner_w, sh);
            top += sh;
        }
        Kind::Settings => {
            let th = room(top, snap(TABS_H * s));
            let tw = snap(TAB_W * s).min(if tabs == 0 {
                0.0
            } else {
                inner_w / tabs as f32
            });
            g.tabs = (0..tabs)
                .map(|i| Rect::new(x + pad + i as f32 * tw, top, tw, th))
                .collect();
            top += th;
        }
        Kind::Inbox => {
            let aw = snap(ACTION_W * s);
            let ah = side;
            let right = close.x - snap(8.0 * s);
            // The title and its crumb keep INBOX_TITLE_W: an action that
            // would crowd them is left to its key (m, c).
            let title_room = x + pad + snap(INBOX_TITLE_W * s);
            for i in 0..2 {
                let ax = right - (i as f32 + 1.0) * aw - i as f32 * snap(8.0 * s);
                if ax >= title_room {
                    g.actions
                        .push(Rect::new(ax, y + (header_h - ah) / 2.0, aw, ah));
                }
            }
        }
        Kind::Diff
        | Kind::PullRequest
        | Kind::Queues
        | Kind::Usage
        | Kind::Monitor
        | Kind::Calendar
        | Kind::Pipeline
        | Kind::Shares
        | Kind::ThemeBuilder
        | Kind::SetupWizard
        | Kind::Media
        | Kind::Replay
        | Kind::Gallery => {}
    }

    let body_h = (footer.y - top).max(0.0);
    if kind == Kind::Help {
        let lw = snap(LIST_W * s).min(inner_w * 0.4).max(0.0);
        g.list = Rect::new(x + pad, top, lw, body_h);
        let gap = snap(PAD * s).min((inner_w - lw).max(0.0));
        g.body = Rect::new(
            x + pad + lw + gap,
            top,
            (inner_w - lw - gap).max(0.0),
            body_h,
        );
    } else {
        g.body = Rect::new(x + pad, top, inner_w, body_h);
    }
    g
}

/// `n` rows of height `row_h` stacked in `area`, the first at `top` (a row
/// index): the rects of the rows that fit, whole rows only.
pub fn rows(area: Rect, row_h: f32, top: usize, n: usize) -> Vec<Rect> {
    if row_h <= 0.0 {
        return Vec::new();
    }
    let fit = (area.h / row_h).floor().max(0.0) as usize;
    (0..fit.min(n.saturating_sub(top)))
        .map(|i| Rect::new(area.x, area.y + i as f32 * row_h, area.w, row_h))
        .collect()
}

/// The account picker's list area under its optional error line: the error
/// band (empty when there is no error) and the list. What the key handler and
/// the painter both use, so the rows a key scrolls to are the rows drawn.
pub fn bindings_list(body: Rect, scale: f32, error: bool, confirmation: bool) -> (Rect, Rect) {
    let eh = if error {
        snap(PICKER_ERROR_H * if confirmation { 4.0 } else { 1.0 } * scale.max(0.0))
            .min(body.h)
    } else {
        0.0
    };
    (
        Rect::new(body.x, body.y, body.w, eh),
        Rect::new(body.x, body.y + eh, body.w, (body.h - eh).max(0.0)),
    )
}

/// How many whole rows of `row_h` fit in `area`.
pub fn capacity(area: Rect, row_h: f32) -> usize {
    if row_h <= 0.0 {
        0
    } else {
        (area.h / row_h).floor().max(0.0) as usize
    }
}

/// The help page's viewport: the body, with a little air so text does not touch
/// the box's edge.
pub fn page_view(body: Rect, scale: f32) -> Rect {
    let pad = snap(8.0 * scale.max(0.0));
    Rect::new(body.x + pad, body.y, (body.w - 2.0 * pad).max(0.0), body.h)
}

/// The theme tab's two columns: the preset list and the preview card.
pub fn theme_areas(body: Rect, scale: f32) -> (Rect, Rect) {
    let s = scale.max(0.0);
    let list_w = snap((300.0 * s).min(body.w * 0.55));
    let gap = snap(PAD * s).min((body.w - list_w).max(0.0));
    let list = Rect::new(body.x, body.y, list_w, body.h);
    let preview = Rect::new(
        body.x + list_w + gap,
        body.y,
        (body.w - list_w - gap).max(0.0),
        body.h,
    );
    (list, preview)
}

/// Logical height of the theme builder's role rows.
pub const BUILDER_ROW_H: f32 = 32.0;
/// Logical height of the line under its controls.
pub const BUILDER_STATUS_H: f32 = 24.0;
/// Logical air above its controls, under the header rule.
pub const BUILDER_GAP: f32 = 6.0;

/// The theme builder's three bands: the control row (base, name, save,
/// reset), the one-line status under it, and the role list.
pub fn builder_areas(body: Rect, scale: f32) -> (Rect, Rect, Rect) {
    let s = scale.max(0.0);
    let gap = snap(BUILDER_GAP * s).min(body.h);
    let controls_h = snap(crate::ui::tokens::size::CONTROL_H * s).min((body.h - gap).max(0.0));
    let status_h = snap(BUILDER_STATUS_H * s).min((body.h - gap - controls_h).max(0.0));
    let list_h = (body.h - gap - controls_h - status_h).max(0.0);
    (
        Rect::new(body.x, body.y + gap, body.w, controls_h),
        Rect::new(body.x, body.y + gap + controls_h, body.w, status_h),
        Rect::new(body.x, body.y + gap + controls_h + status_h, body.w, list_h),
    )
}

/// The key-binding viewer's column heading band, the rows below it, and the
/// detail band of the selected binding at the bottom.
pub fn keymap_areas(body: Rect, scale: f32) -> (Rect, Rect, Rect) {
    let row = snap(LIST_ROW_H * scale.max(0.0));
    let head_h = row.min(body.h);
    let detail_h = row.min((body.h - head_h).max(0.0));
    let rows_h = (body.h - head_h - detail_h).max(0.0);
    (
        Rect::new(body.x, body.y, body.w, head_h),
        Rect::new(body.x, body.y + head_h, body.w, rows_h),
        Rect::new(body.x, body.y + head_h + rows_h, body.w, detail_h),
    )
}

/// Logical height of one diff line (the mono face, a little leading).
pub const DIFF_LINE_H: f32 = 20.0;
/// The height of one diff line at `scale`, in physical px.
pub fn diff_line_h(scale: f32) -> f32 {
    snap(DIFF_LINE_H * scale.max(0.0))
}

/// Logical height of the diff's action bar.
const DIFF_BAR_H: f32 = 32.0;
/// Logical height of the diff's explanatory caption.
const DIFF_CAPTION_H: f32 = 20.0;
/// Logical height of the commit message editor.
const DIFF_EDITOR_H: f32 = 72.0;
/// Logical height of the editor's counter line.
const DIFF_COUNTER_H: f32 = 20.0;
/// Logical height of the selected file's name row.
const DIFF_HEAD_H: f32 = 28.0;
/// Logical height below which the file list and the lines are not worth
/// shrinking further for the editor.
const DIFF_MIN_CONTENT_H: f32 = 96.0;

/// The pieces of the diff box's body.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DiffAreas {
    /// The action buttons' row.
    pub actions: Rect,
    /// The row of view buttons (Branch, Unstaged, Staged, layout, paging)
    /// under the actions (empty when there is no room; the keys still work).
    pub views: Rect,
    /// The caption under the buttons (empty when there is no room).
    pub caption: Rect,
    /// The changed files.
    pub list: Rect,
    /// The selected file's name and view mode.
    pub head: Rect,
    /// The diff lines of the selected hunk.
    pub lines: Rect,
    /// The commit message editor (empty when there is no room).
    pub editor: Rect,
    /// The editor's subject counter (empty when there is no room).
    pub counter: Rect,
    /// The x of the divider between the list and the lines.
    pub split: f32,
}

/// The diff box's body cut into [`DiffAreas`]. The action bar and the file
/// and line area always come first; when the box is short the caption, the
/// editor and then the counter give way (each whole or not at all), so the
/// diff keeps at least [`DIFF_MIN_CONTENT_H`] (or whatever is left).
pub fn diff_areas(body: Rect, scale: f32) -> DiffAreas {
    let s = scale.max(0.0);
    let gap = snap(8.0 * s);
    let bottom = body.y + body.h;
    let bar_h = snap(DIFF_BAR_H * s).min(body.h);
    let mut spare = (body.h - bar_h - snap(DIFF_MIN_CONTENT_H * s) - 2.0 * gap).max(0.0);
    // Whole bands only: a caption, editor or counter squeezed into less than
    // its text's height would spill over its neighbours, so each is either
    // given all it wants or left out.
    let mut take = |want: f32| {
        if want > spare {
            return 0.0;
        }
        spare -= want;
        want
    };
    let views_gap = snap(4.0 * s);
    let views_h = take(bar_h + views_gap);
    let caption_h = take(snap(DIFF_CAPTION_H * s));
    let editor_h = take(snap(DIFF_EDITOR_H * s));
    let counter_h = if editor_h > 0.0 {
        take(snap(DIFF_COUNTER_H * s))
    } else {
        0.0
    };
    let actions = Rect::new(body.x, body.y, body.w, bar_h);
    let views = if views_h > 0.0 {
        Rect::new(body.x, actions.y + bar_h + views_gap, body.w, bar_h)
    } else {
        Rect::new(body.x, actions.y + bar_h, body.w, 0.0)
    };
    let caption = Rect::new(body.x, actions.y + bar_h + views_h, body.w, caption_h);
    let counter = Rect::new(body.x, bottom - counter_h, body.w, counter_h);
    let editor = Rect::new(body.x, counter.y - editor_h, body.w, editor_h);
    let top = (caption.y + caption_h + gap).min(bottom);
    let mid_bottom = if editor_h > 0.0 {
        editor.y - gap
    } else {
        bottom
    };
    let mid_h = (mid_bottom - top).max(0.0);
    let split = snap(body.x + body.w * crate::ui::tokens::size::DIFF_FILES_FRAC);
    let list = Rect::new(body.x, top, (split - body.x - gap).max(0.0), mid_h);
    let right_x = split + gap;
    let right_w = (body.x + body.w - right_x).max(0.0);
    let head_h = snap(DIFF_HEAD_H * s).min(mid_h);
    let head = Rect::new(right_x, top, right_w, head_h);
    let lines = Rect::new(right_x, top + head_h, right_w, (mid_h - head_h).max(0.0));
    DiffAreas {
        actions,
        views,
        caption,
        list,
        head,
        lines,
        editor,
        counter,
        split,
    }
}

/// The toast stack: the rect of toast `i` of `n`, stacked upward from the
/// bottom-right corner of `window` above the status bar (`status_h` physical
/// px). Toast `0` is the oldest and sits highest.
pub fn toast_rects(window: Rect, scale: f32, status_h: f32, heights: &[f32]) -> Vec<Rect> {
    let s = scale.max(0.0);
    let w = snap((360.0 * s).min((window.w - 2.0 * MARGIN * s).max(0.0)));
    let gap = snap(8.0 * s);
    let x = snap(window.x + window.w - w - MARGIN * s);
    let mut bottom = window.y + window.h - status_h - snap(MARGIN * s);
    let mut out = vec![Rect::default(); heights.len()];
    for (i, h) in heights.iter().enumerate().rev() {
        let y = bottom - h;
        if y < window.y {
            // No room above: the older toasts are not drawn (see `Toasts::visible`).
            break;
        }
        out[i] = Rect::new(x, y, w, *h);
        bottom = y - gap;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inside(r: Rect, w: Rect) -> bool {
        r.is_empty()
            || (r.x >= w.x - 0.01
                && r.y >= w.y - 0.01
                && r.x + r.w <= w.x + w.w + 0.01
                && r.y + r.h <= w.y + w.h + 0.01)
    }

    fn disjoint(a: Rect, b: Rect) -> bool {
        a.is_empty()
            || b.is_empty()
            || a.x + a.w <= b.x + 0.01
            || b.x + b.w <= a.x + 0.01
            || a.y + a.h <= b.y + 0.01
            || b.y + b.h <= a.y + 0.01
    }

    #[test]
    fn the_diff_areas_stay_inside_the_body_and_do_not_overlap_at_any_size() {
        for w in [0.0, 1.0, 40.0, 200.0, 360.0, 640.0, 955.0, 1280.0, 3000.0] {
            for h in [0.0, 10.0, 120.0, 250.0, 654.0, 800.0, 2000.0] {
                for s in [1.0, 1.5, 2.65] {
                    let body = Rect::new(10.0, 20.0, w, h);
                    let a = diff_areas(body, s);
                    let tag = format!("{w}x{h}@{s}");
                    let parts = [
                        ("actions", a.actions),
                        ("views", a.views),
                        ("caption", a.caption),
                        ("list", a.list),
                        ("head", a.head),
                        ("lines", a.lines),
                        ("editor", a.editor),
                        ("counter", a.counter),
                    ];
                    for (name, r) in parts {
                        assert!(inside(r, body), "{tag}: {name} {r:?} outside {body:?}");
                    }
                    for (i, (an, ar)) in parts.iter().enumerate() {
                        for (bn, br) in &parts[i + 1..] {
                            // The head and the lines are one column; the list
                            // beside them.
                            assert!(
                                disjoint(*ar, *br),
                                "{tag}: {an} {ar:?} overlaps {bn} {br:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_short_diff_box_drops_the_caption_then_the_editor_before_the_diff() {
        let roomy = diff_areas(Rect::new(0.0, 0.0, 1200.0, 700.0), 1.0);
        assert!(roomy.caption.h > 0.0 && roomy.editor.h > 0.0 && roomy.counter.h > 0.0);
        let tiny = diff_areas(Rect::new(0.0, 0.0, 1200.0, 150.0), 1.0);
        assert_eq!(tiny.editor.h, 0.0);
        assert!(tiny.lines.h > 0.0);
    }

    #[test]
    fn every_piece_is_inside_the_box_and_the_pieces_do_not_overlap_at_any_size() {
        for kind in [
            Kind::Help,
            Kind::Settings,
            Kind::Keymap,
            Kind::Inbox,
            Kind::Diff,
            Kind::PullRequest,
            Kind::Checks,
            Kind::Queues,
            Kind::Bindings,
            Kind::Search,
            Kind::Launch,
            Kind::Usage,
            Kind::Monitor,
            Kind::Calendar,
            Kind::Pipeline,
            Kind::Shares,
            Kind::ThemeBuilder,
            Kind::SetupWizard,
            Kind::Media,
            Kind::Replay,
            Kind::Gallery,
        ] {
            for w in [0.0, 1.0, 40.0, 200.0, 360.0, 640.0, 955.0, 1280.0, 3000.0] {
                for h in [0.0, 10.0, 120.0, 250.0, 654.0, 800.0, 2000.0] {
                    for s in [1.0, 1.5, 2.65] {
                        let win = Rect::new(0.0, 0.0, w, h);
                        let g = geom(kind, win, s, 4);
                        let tag = format!("{kind:?} {w}x{h}@{s}");
                        assert!(inside(g.panel, win), "{tag}: panel {g:?}");
                        for (name, r) in [
                            ("header", g.header),
                            ("close", g.close),
                            ("search", g.search),
                            ("list", g.list),
                            ("body", g.body),
                            ("footer", g.footer),
                        ] {
                            assert!(
                                inside(r, g.panel),
                                "{tag}: {name} {r:?} outside {:?}",
                                g.panel
                            );
                            assert!(r.w >= 0.0 && r.h >= 0.0, "{tag}: {name} negative");
                        }
                        for r in g.tabs.iter().chain(&g.actions) {
                            assert!(inside(*r, g.panel), "{tag}: {r:?}");
                        }
                        assert!(
                            disjoint(g.header, g.body)
                                && disjoint(g.body, g.footer)
                                && disjoint(g.search, g.body),
                            "{tag}: bands overlap {g:?}"
                        );
                        assert!(disjoint(g.list, g.body), "{tag}: list and body overlap");
                    }
                }
            }
        }
    }

    #[test]
    fn a_box_sized_to_its_content_is_never_taller_than_its_kind_or_shorter_than_the_minimum() {
        let win = Rect::new(0.0, 0.0, 1600.0, 1200.0);
        let full = geom(Kind::Pipeline, win, 1.0, 0);
        let small = geom_fit(Kind::Pipeline, win, 1.0, 0, Some(fit_height(100.0)));
        assert!(
            small.panel.h < full.panel.h && small.panel.h >= FIT_MIN_H - 1.0,
            "{small:?}"
        );
        let huge = geom_fit(Kind::Pipeline, win, 1.0, 0, Some(fit_height(9_999.0)));
        assert_eq!(huge.panel, full.panel);
        assert_eq!(
            geom_fit(Kind::Pipeline, win, 1.0, 0, None).panel,
            full.panel
        );
        assert!(inside(small.body, small.panel) && disjoint(small.body, small.footer));
    }

    #[test]
    fn the_builder_bands_stack_inside_the_body_and_never_overlap() {
        for w in [0.0, 100.0, 400.0, 900.0] {
            for h in [0.0, 30.0, 100.0, 300.0, 700.0] {
                for s in [1.0, 2.65] {
                    let body = Rect::new(10.0, 20.0, w, h);
                    let (controls, status, list) = builder_areas(body, s);
                    for r in [controls, status, list] {
                        assert!(inside(r, body), "{w}x{h}@{s}: {r:?}");
                    }
                    assert!(
                        disjoint(controls, status)
                            && disjoint(status, list)
                            && disjoint(controls, list),
                        "{w}x{h}@{s}"
                    );
                    let gap = controls.y - body.y;
                    assert!(
                        (gap + controls.h + status.h + list.h - h).abs() < 0.01,
                        "{w}x{h}@{s}: the bands and the air above them use the whole body"
                    );
                }
            }
        }
    }

    #[test]
    fn the_theme_columns_and_the_keymap_bands_stay_inside_the_body() {
        for w in [0.0, 100.0, 400.0, 900.0] {
            for h in [0.0, 30.0, 300.0] {
                let body = Rect::new(10.0, 20.0, w, h);
                let (list, preview) = theme_areas(body, 1.0);
                assert!(
                    inside(list, body) && inside(preview, body) && disjoint(list, preview),
                    "{w}x{h}"
                );
                let (head, rows, detail) = keymap_areas(body, 1.0);
                assert!(
                    inside(head, body) && inside(rows, body) && inside(detail, body),
                    "{w}x{h}"
                );
                assert!(
                    disjoint(head, rows) && disjoint(rows, detail) && disjoint(head, detail),
                    "{w}x{h}"
                );
                assert!(inside(page_view(body, 1.0), body));
            }
        }
    }

    #[test]
    fn the_help_has_a_contents_column_and_the_others_do_not() {
        let win = Rect::new(0.0, 0.0, 1280.0, 800.0);
        let help = geom(Kind::Help, win, 1.0, 0);
        assert!(!help.list.is_empty() && !help.search.is_empty() && !help.body.is_empty());
        assert!(
            help.list.x + help.list.w <= help.body.x,
            "the column is left of the page"
        );
        assert!(geom(Kind::Keymap, win, 1.0, 0).list.is_empty());
        let settings = geom(Kind::Settings, win, 1.0, 4);
        assert_eq!(settings.tabs.len(), 4);
        assert!(settings.search.is_empty());
        let inbox = geom(Kind::Inbox, win, 1.0, 0);
        assert_eq!(inbox.actions.len(), 2);
        assert!(inbox.actions.iter().all(|a| disjoint(*a, inbox.close)));
    }

    #[test]
    fn the_box_is_centred_and_shrinks_with_the_window() {
        let g = geom(Kind::Help, Rect::new(0.0, 0.0, 1280.0, 800.0), 1.0, 0);
        assert_eq!(g.panel.x * 2.0 + g.panel.w, 1280.0);
        let small = geom(Kind::Help, Rect::new(0.0, 0.0, 400.0, 300.0), 1.0, 0);
        assert!(small.panel.w < g.panel.w && small.panel.w <= 400.0 - 2.0 * MARGIN + 0.5);
    }

    #[test]
    fn rows_are_whole_and_start_at_the_top_index() {
        let area = Rect::new(10.0, 20.0, 100.0, 95.0);
        let r = rows(area, 30.0, 2, 10);
        assert_eq!(r.len(), 3, "95px holds three 30px rows");
        assert_eq!((r[0].y, r[1].y), (20.0, 50.0));
        assert_eq!(rows(area, 30.0, 9, 10).len(), 1, "the last row only");
        assert!(rows(area, 30.0, 10, 10).is_empty());
        assert_eq!(capacity(area, 30.0), 3);
        assert_eq!(capacity(area, 0.0), 0);
    }

    #[test]
    fn toasts_stack_upward_from_the_bottom_right_and_never_leave_the_window() {
        let win = Rect::new(0.0, 0.0, 1280.0, 800.0);
        let r = toast_rects(win, 1.0, 24.0, &[60.0, 60.0, 80.0]);
        assert!(r[2].y > r[1].y && r[1].y > r[0].y, "the newest is lowest");
        assert!(r.iter().all(|t| inside(*t, win)));
        assert!(r.windows(2).all(|p| disjoint(p[0], p[1])));
        assert!(r[2].y + r[2].h <= win.h - 24.0, "above the status bar");
        // Too many for the window: the oldest are dropped (zero rects), the newest kept.
        let many = toast_rects(Rect::new(0.0, 0.0, 400.0, 200.0), 1.0, 24.0, &[60.0; 8]);
        assert!(many[7].w > 0.0 && many[0].is_empty());
        assert!(
            many.iter()
                .all(|t| inside(*t, Rect::new(0.0, 0.0, 400.0, 200.0)))
        );
    }
}
