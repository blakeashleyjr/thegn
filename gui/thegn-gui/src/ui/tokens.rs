//! Design tokens: the **only** place a spacing, size, radius, opacity,
//! duration or colour number lives.
//!
//! Everything here is in *logical* pixels (or unitless ratios); a [`Tokens`]
//! value binds them to a scale factor and a theme, so a draw site writes
//! `p.sp(space::MD)` or `t.roles.text`, never `12.0` or `Rgba(..)`. A test
//! (`ui::lint`) greps the view and ui sources and fails on a new literal.
//!
//! - **Spacing** is a 4 px scale: 0, 2, 4, 8, 12, 16, 20, 24, 32, 48.
//! - **Type** is five steps plus an overline and two mono steps; each step
//!   fixes size, line height and weight, so a row's height follows its text.
//! - **Colour roles** are resolved from the theme preset per preset. Text
//!   roles are *adjusted* toward black or white until they meet WCAG AA
//!   (4.5:1) on every surface they are drawn on, so no preset can ship
//!   unreadable text; `ui::tokens::tests` checks all of them.
//! - **Motion** is a table of durations and easings; [`Tokens::reduced_motion`]
//!   collapses every duration to zero.

use std::time::Duration;

use thegn_gfx::{FontFamily, Rgba, TextStyle};

use crate::theme::{Theme, alpha, mix};

/// The 4 px spacing scale (logical px).
pub mod space {
    /// No gap.
    pub const NONE: f32 = 0.0;
    /// Hairline nudges (icon internals).
    pub const XXS: f32 = 2.0;
    /// Tight: icon to label.
    pub const XS: f32 = 4.0;
    /// Related items.
    pub const SM: f32 = 8.0;
    /// Row padding.
    pub const MD: f32 = 12.0;
    /// Section padding.
    pub const LG: f32 = 16.0;
    /// Large inset.
    pub const XL: f32 = 20.0;
    /// Block gap.
    pub const XXL: f32 = 24.0;
    /// Region gap.
    pub const XXXL: f32 = 32.0;
    /// Hero spacing.
    pub const HUGE: f32 = 48.0;
}

/// Corner radii (logical px).
pub mod radius {
    /// Square.
    pub const NONE: f32 = 0.0;
    /// Icon internals.
    pub const XS: f32 = 2.0;
    /// Small controls.
    pub const SM: f32 = 4.0;
    /// Rows, buttons, inputs.
    pub const MD: f32 = 6.0;
    /// Popovers and modals.
    pub const LG: f32 = 10.0;
    /// Fully rounded (pills, dots); the painter clamps to half the short side.
    pub const FULL: f32 = 1000.0;
}

/// Border widths (logical px; a hairline is at least one physical pixel).
pub mod border {
    /// Separators and control outlines.
    pub const HAIR: f32 = 1.0;
    /// Heavier marks (icon strokes, the worktree mark).
    pub const STRONG: f32 = 1.5;
    /// The focus ring.
    pub const FOCUS: f32 = 2.0;
}

/// Opacity steps for tints drawn over a surface. Hover and pressed tint with
/// the text colour; selected and state chips tint with their hue.
pub mod opacity {
    /// Hover wash.
    pub const HOVER: f32 = 0.06;
    /// Pressed wash.
    pub const PRESSED: f32 = 0.10;
    /// Selected row and state-chip background.
    pub const TINT: f32 = 0.16;
    /// Outlines of tinted things; the unfocused focus ring; disabled content.
    pub const OUTLINE: f32 = 0.40;
    /// Softened separators.
    pub const SOFT: f32 = 0.60;
    /// Selected text in an input.
    pub const SELECTION: f32 = 0.35;
    /// The pane/focus ring when the window or panel lacks focus.
    pub const DISABLED: f32 = 0.40;
}

/// Touch gesture thresholds (logical px, scaled by the recogniser, and
/// monotonic milliseconds).
pub mod touch {
    /// Movement smaller than this remains a tap or a stationary hold.
    pub const TAP_SLOP: f32 = 12.0;
    /// Minimum pair-distance change that is classified as pinch zoom.
    pub const PINCH_MIN_DELTA: f32 = 4.0;
    /// Minimum movement of one finger, or of two fingers' centroid, to emit a
    /// scroll update.
    pub const MOVE_MIN_DELTA: f32 = 4.0;
    /// Hold duration that opens a context menu.
    pub const LONG_PRESS_MS: u64 = 500;
}

/// Icon sizes (logical px).
pub mod icon {
    /// Inline with caption text.
    pub const SM: f32 = 12.0;
    /// Toolbar icons.
    pub const MD: f32 = 16.0;
    /// Share of a window glyph's width its filled column takes.
    pub const COLUMN_FRAC: f32 = 0.36;
    /// Share of the icon box a "+" arm spans (the whole mark, end to end). It
    /// was a fixed 5 px in a 16 px box, which read as a speck.
    pub const PLUS_FRAC: f32 = 0.62;
    /// The "more" icon's three dots: dot diameter and gap, as shares of the box.
    pub const MORE_DOT_FRAC: f32 = 0.16;
    /// See [`MORE_DOT_FRAC`].
    pub const MORE_GAP_FRAC: f32 = 0.14;
    /// Dots in the "more" icon.
    pub const MORE_DOTS: usize = 3;
    /// Empty-state icons.
    pub const LG: f32 = 20.0;
}

/// Component sizes (logical px) — the layout's vocabulary.
pub mod size {
    /// Every interactive region is at least this large (a hit target, not a
    /// visual): the painter grows a smaller region to it.
    pub const MIN_HIT: f32 = 24.0;
    /// Masthead height.
    pub const MASTHEAD_H: f32 = 40.0;
    /// Tab bar height.
    pub const TABBAR_H: f32 = 36.0;
    /// Status bar height.
    pub const STATUS_H: f32 = 24.0;
    /// Floating touch accessory row height.
    pub const TOUCH_ROW_H: f32 = 32.0;
    /// Width of a touch accessory key.
    pub const TOUCH_KEY_W: f32 = 44.0;
    /// Width of the touch accessory's wider keys (Ctrl, Paste).
    pub const TOUCH_MOD_W: f32 = 52.0;
    /// Pane header strip.
    pub const PANE_HEADER_H: f32 = 28.0;
    /// Inset between a pane's edge and its grid.
    pub const PANE_PAD: f32 = 8.0;
    /// Sidebar / panel title row.
    pub const SECTION_HEADER_H: f32 = 36.0;
    /// Repo and "other sessions" rows.
    pub const ROW_GROUP: f32 = 32.0;
    /// Worktree rows.
    pub const ROW_WORKTREE: f32 = 28.0;
    /// Session rows.
    pub const ROW_SESSION: f32 = 24.0;
    /// Icon buttons (header toolbar, tab close, row "+").
    pub const ICON_BUTTON: f32 = 20.0;
    /// Gap between toolbar buttons (keeps a 24 px pitch).
    pub const ICON_BUTTON_GAP: f32 = 4.0;
    /// Chips and pills.
    pub const CHIP_H: f32 = 20.0;
    /// Masthead control height.
    pub const CONTROL_H: f32 = 28.0;
    /// The pane header's mode chip.
    pub const MODE_CHIP_W: f32 = 96.0;
    /// The masthead palette chip.
    pub const MAST_PALETTE_W: f32 = 120.0;
    /// A masthead toggle.
    pub const MAST_BUTTON_W: f32 = 28.0;
    /// The masthead's "TUI mode" button.
    pub const MAST_TUI_W: f32 = 44.0;
    /// The masthead's "terminal" button, shown only while a narrow window is
    /// showing one zone at a time.
    pub const MAST_TERMINAL_W: f32 = 48.0;
    /// The masthead shows the TUI button only in windows at least this wide
    /// (logical px); below it the palette and toggles keep the room.
    pub const MAST_TUI_MIN_WINDOW: f32 = 700.0;
    /// Width the masthead keeps free for its live/worktree counts.
    pub const MAST_COUNTS_W: f32 = 180.0;
    /// The masthead drops its worktree counts unless at least this much room
    /// is left between them and the identity text on their left.
    pub const MAST_MIN_MIDDLE: f32 = 48.0;
    /// The masthead's daemon / banner text is not drawn in a gap narrower than this.
    pub const MAST_MIN_TEXT: f32 = 40.0;
    /// Drag target of a split border.
    pub const SPLIT_HIT: f32 = 8.0;
    /// Drag target of a side panel's edge.
    pub const EDGE_HIT: f32 = 8.0;
    /// Narrowest tab.
    pub const TAB_MIN: f32 = 112.0;
    /// Widest tab.
    pub const TAB_MAX: f32 = 224.0;
    /// The new-tab button.
    pub const NEW_TAB_W: f32 = 36.0;
    /// Sidebar bounds and default.
    pub const SIDEBAR_MIN: f32 = 168.0;
    /// Widest sidebar.
    pub const SIDEBAR_MAX: f32 = 560.0;
    /// Default sidebar width.
    pub const SIDEBAR_DEFAULT: f32 = 272.0;
    /// Right panel bounds and default.
    pub const PANEL_MIN: f32 = 224.0;
    /// Widest panel.
    pub const PANEL_MAX: f32 = 600.0;
    /// Default panel width.
    pub const PANEL_DEFAULT: f32 = 304.0;
    /// The center keeps at least this width.
    pub const CENTER_MIN: f32 = 240.0;
    /// The palette's width bound.
    pub const PALETTE_W: f32 = 640.0;
    /// Palette query row.
    pub const PALETTE_INPUT_H: f32 = 44.0;
    /// Palette item row.
    pub const PALETTE_ITEM_H: f32 = 32.0;
    /// Palette distance from the top edge, below the masthead.
    pub const PALETTE_TOP: f32 = 40.0;
    /// Scrollbar thumb width.
    pub const SCROLLBAR: f32 = 6.0;
    /// A switch's track.
    pub const TOGGLE_W: f32 = 32.0;
    /// A switch's track height (and knob diameter + inset).
    pub const TOGGLE_H: f32 = 16.0;
    /// The caret's width.
    pub const CARET_W: f32 = 2.0;
    /// A status dot.
    pub const DOT: f32 = 8.0;
    /// A tab/row accent bar.
    pub const ACCENT_BAR: f32 = 2.0;
    /// Tooltip max width.
    pub const TOOLTIP_MAX_W: f32 = 280.0;
    /// The pull request overlay's "Open in browser" button width.
    pub const PR_BROWSER_BUTTON_W: f32 = 120.0;
    /// The checks overlay's rerun / cancel button width.
    pub const CHECK_ACTION_W: f32 = 96.0;
    /// The checks overlay: the share of the body the check list takes (the
    /// log viewer gets the rest).
    pub const CHECKS_LIST_FRAC: f32 = 0.38;
    /// The diff overlay: the share of the body the file list takes.
    pub const DIFF_FILES_FRAC: f32 = 0.31;
    /// The diff overlay's commit message editor height, in rows.
    pub const COMMIT_EDITOR_ROWS: f32 = 3.0;
    /// The queues overlay's column count (merge queue, PR queue, issues).
    pub const QUEUE_COLUMNS: f32 = 3.0;
    /// Account, bundle and identity picker logical width.
    pub const BINDINGS_W: f32 = 680.0;
    /// Account, bundle and identity picker logical height.
    pub const BINDINGS_H: f32 = 560.0;
    /// Global search surface width.
    pub const SEARCH_W: f32 = 1080.0;
    /// Global search surface height.
    pub const SEARCH_H: f32 = 760.0;
    /// Account usage overlay logical width.
    pub const USAGE_W: f32 = 760.0;
    /// Account usage overlay logical height.
    pub const USAGE_H: f32 = 640.0;
    /// Service and client monitor overlay logical width.
    pub const MONITOR_W: f32 = 920.0;
    /// Service and client monitor overlay logical height.
    pub const MONITOR_H: f32 = 720.0;
    /// A two-line row: where the second line starts, as a share of the row.
    pub const SUBLINE_TOP_FRAC: f32 = 0.55;
    /// A two-line row: the second line's height, as a share of the row.
    pub const SUBLINE_H_FRAC: f32 = 0.45;
    /// The panel's Fetch / Pull / Push row: the button count.
    pub const SYNC_BUTTONS: f32 = 3.0;
    /// The panel's narrowest width (logical px) that still shows a changed
    /// file's stage and unstage chips beside its path.
    pub const PANEL_CHIPS_MIN_W: f32 = 230.0;
    /// The share of its alpha stale data keeps (1 draws it as live, 0 hides
    /// it): dimmed, still readable.
    pub const STALE_DIM: f32 = 0.55;
    /// The share of the sidebar header a stale age may take before it is
    /// shortened (the title keeps the rest).
    pub const STALE_LABEL_FRAC: f32 = 0.6;
    /// Below this width a diff file row drops its +/- counts for the path.
    pub const DIFF_NARROW_LIST_W: f32 = 160.0;
    /// Below this width a unified diff row drops its old-side line numbers.
    pub const DIFF_NARROW_LINES_W: f32 = 320.0;
    /// A usage meter's bar thickness.
    pub const METER_H: f32 = 8.0;
    /// The meter row's window label column.
    pub const METER_LABEL_W: f32 = 64.0;
    /// The meter row's percentage column.
    pub const METER_PCT_W: f32 = 48.0;
    /// The meter row's "resets in" column.
    pub const METER_RESET_W: f32 = 150.0;
    /// Body width below which the "resets in" column is dropped.
    pub const METER_RESET_MIN_W: f32 = 520.0;
    /// The spend card's figures column appears from this body width.
    pub const SPEND_NOTES_MIN_W: f32 = 360.0;
    /// The targets table's status column.
    pub const TABLE_STATUS_W: f32 = 72.0;
    /// The targets table's samples column.
    pub const TABLE_SAMPLES_W: f32 = 72.0;
    /// The targets table's last-seen column.
    pub const TABLE_SEEN_W: f32 = 150.0;
    /// Body width below which the table drops its last-seen column.
    pub const TABLE_SEEN_MIN_W: f32 = 520.0;
    /// Body width below which the table drops its samples column.
    pub const TABLE_SAMPLES_MIN_W: f32 = 380.0;
}

/// The terminal's default font size (logical px).
pub const TERMINAL_PX: f32 = 14.0;
/// Fit-to-pane never shrinks a grid below this font size (physical px): the
/// smallest size that is still readable. Below it the grid is clipped instead
/// (a 100x30 observer once shrank to 39% and could not be read).
pub const FIT_FLOOR_PX: f32 = 9.0;

/// Painter's-order layers (`DisplayList::z`).
pub mod z {
    /// Chrome zones.
    pub const CHROME: i32 = 0;
    /// Terminal panes.
    pub const PANE: i32 = 1;
    /// Rings and handles above the panes.
    pub const PANE_TOP: i32 = 2;
    /// Menus and popovers.
    pub const MENU: i32 = 8;
    /// A modal's scrim.
    pub const SCRIM: i32 = 9;
    /// A modal's content.
    pub const MODAL: i32 = 10;
    /// The scrim of a dialog asked from inside a modal (it dims that modal).
    pub const DIALOG_SCRIM: i32 = 11;
    /// A dialog: above every surface it can be asked from (discard, cancel a
    /// run, push).
    pub const DIALOG: i32 = 12;
    /// Toasts.
    pub const TOAST: i32 = 13;
    /// Tooltips (always on top).
    pub const TOOLTIP: i32 = 14;
}

/// Shadow parameters for one elevation level.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Elevation {
    /// Blur radius (logical px).
    pub blur: f32,
    /// Vertical offset (logical px).
    pub dy: f32,
    /// Peak shadow opacity.
    pub alpha: f32,
}

impl Elevation {
    /// Flat: no shadow.
    pub const E0: Self = Self {
        blur: 0.0,
        dy: 0.0,
        alpha: 0.0,
    };
    /// Raised: a hairline lift.
    pub const E1: Self = Self {
        blur: 4.0,
        dy: 1.0,
        alpha: 0.08,
    };
    /// Popover and menu.
    pub const E2: Self = Self {
        blur: 12.0,
        dy: 4.0,
        alpha: 0.16,
    };
    /// Modal.
    pub const E3: Self = Self {
        blur: 24.0,
        dy: 8.0,
        alpha: 0.24,
    };
}

/// A type-scale step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Type {
    /// 11/14.
    Caption,
    /// 12/16.
    Label,
    /// 13/18 — the default UI text.
    Body,
    /// 15/20.
    Title,
    /// 18/24.
    Heading,
    /// 11/14 bold: section headers and chips (drawn upper-case by callers).
    Overline,
    /// 13/18 monospace.
    Mono,
    /// 12/16 monospace: key hints and codes.
    MonoLabel,
}

/// A step's numbers (logical px).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TypeSpec {
    /// Face.
    pub family: FontFamily,
    /// Font size.
    pub size: f32,
    /// Line height.
    pub line: f32,
    /// Bold weight.
    pub bold: bool,
}

impl Type {
    /// Every step.
    pub const ALL: [Type; 8] = [
        Type::Caption,
        Type::Label,
        Type::Body,
        Type::Title,
        Type::Heading,
        Type::Overline,
        Type::Mono,
        Type::MonoLabel,
    ];

    /// This step's numbers.
    pub const fn spec(self) -> TypeSpec {
        let (family, size, line, bold) = match self {
            Type::Caption => (FontFamily::Sans, 11.0, 14.0, false),
            Type::Label => (FontFamily::Sans, 12.0, 16.0, false),
            Type::Body => (FontFamily::Sans, 13.0, 18.0, false),
            Type::Title => (FontFamily::Sans, 15.0, 20.0, false),
            Type::Heading => (FontFamily::Sans, 18.0, 24.0, true),
            Type::Overline => (FontFamily::Sans, 11.0, 14.0, true),
            Type::Mono => (FontFamily::Mono, 13.0, 18.0, false),
            Type::MonoLabel => (FontFamily::Mono, 12.0, 16.0, false),
        };
        TypeSpec {
            family,
            size,
            line,
            bold,
        }
    }
}

/// How a value moves between two states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Easing {
    /// Constant speed.
    Linear,
    /// Decelerating (quadratic).
    EaseOut,
    /// Decelerating (cubic): overlays opening.
    EaseOutCubic,
    /// Slow at both ends.
    EaseInOut,
    /// Critically damped spring (no overshoot), settled at `t = 1`.
    Spring,
}

impl Easing {
    /// The eased progress for linear progress `t` (clamped to `0..=1`).
    pub fn apply(self, t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        match self {
            Easing::Linear => t,
            Easing::EaseOut => 1.0 - (1.0 - t) * (1.0 - t),
            Easing::EaseOutCubic => 1.0 - (1.0 - t).powi(3),
            Easing::EaseInOut => {
                if t < 0.5 {
                    2.0 * t * t
                } else {
                    1.0 - (-2.0 * t + 2.0).powi(2) / 2.0
                }
            }
            Easing::Spring => {
                if t >= 1.0 {
                    1.0
                } else {
                    // Critically damped: 1 - (1 + wt) e^(-wt); w = 9 puts the
                    // residual under 1% at t = 1, which is then snapped.
                    let wt = 9.0 * t;
                    1.0 - (1.0 + wt) * (-wt).exp()
                }
            }
        }
    }
}

/// One entry of the motion table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Motion {
    /// Duration in milliseconds.
    pub ms: u32,
    /// Easing.
    pub easing: Easing,
}

impl Motion {
    /// The duration, zero when motion is reduced.
    pub fn duration(self, reduced: bool) -> Duration {
        if reduced {
            Duration::ZERO
        } else {
            Duration::from_millis(u64::from(self.ms))
        }
    }
}

/// The motion table.
pub mod motion {
    use super::{Easing, Motion};

    /// Hover in.
    pub const HOVER_IN: Motion = Motion {
        ms: 80,
        easing: Easing::EaseOut,
    };
    /// Hover out.
    pub const HOVER_OUT: Motion = Motion {
        ms: 120,
        easing: Easing::EaseOut,
    };
    /// Press.
    pub const PRESS: Motion = Motion {
        ms: 60,
        easing: Easing::Linear,
    };
    /// Sidebar / panel resize snap.
    pub const PANEL_SNAP: Motion = Motion {
        ms: 160,
        easing: Easing::Spring,
    };
    /// Palette open (fade plus a short rise).
    pub const PALETTE_OPEN: Motion = Motion {
        ms: 120,
        easing: Easing::EaseOutCubic,
    };
    /// Toast in.
    pub const TOAST_IN: Motion = Motion {
        ms: 200,
        easing: Easing::EaseOut,
    };
    /// Toast out.
    pub const TOAST_OUT: Motion = Motion {
        ms: 160,
        easing: Easing::EaseOut,
    };
    /// Wheel scroll time constant (exponential smoothing).
    pub const WHEEL_TAU_MS: u32 = 60;
    /// Cursor blink half-period.
    pub const CURSOR_BLINK_MS: u32 = 530;
    /// Hover dwell before a tooltip shows.
    pub const TOOLTIP_DELAY_MS: u32 = 500;
    /// How far the palette rises while opening (logical px).
    pub const PALETTE_RISE: f32 = 4.0;
}

/// WCAG relative luminance of an opaque colour.
pub fn luminance(c: Rgba) -> f32 {
    let lin = |v: f32| {
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(c.0[0]) + 0.7152 * lin(c.0[1]) + 0.0722 * lin(c.0[2])
}

/// WCAG contrast ratio of two opaque colours (1..=21).
pub fn contrast(a: Rgba, b: Rgba) -> f32 {
    let (la, lb) = (luminance(a), luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// The lowest contrast of `fg` against any of `surfaces`.
pub fn worst_contrast(fg: Rgba, surfaces: &[Rgba]) -> f32 {
    surfaces
        .iter()
        .map(|s| contrast(fg, *s))
        .fold(f32::INFINITY, f32::min)
}

/// `fg`, moved toward white or black only as far as needed for `min`
/// contrast against every surface. Unchanged when it already passes.
pub fn ensure_contrast(fg: Rgba, surfaces: &[Rgba], min: f32) -> Rgba {
    if worst_contrast(fg, surfaces) >= min {
        return fg;
    }
    let white = Rgba::rgb8(255, 255, 255);
    let black = Rgba::rgb8(0, 0, 0);
    // Toward whichever extreme reaches the target against the worst surface.
    let target = if worst_contrast(white, surfaces) >= worst_contrast(black, surfaces) {
        white
    } else {
        black
    };
    let steps = 50;
    for i in 1..=steps {
        let c = mix(fg, target, i as f32 / steps as f32);
        if worst_contrast(c, surfaces) >= min {
            return c;
        }
    }
    target
}

/// One state hue, in the four forms a draw site needs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tone {
    /// Text and icon colour: the hue, nudged until it reads (AA) on every surface and on its own tint.
    pub fg: Rgba,
    /// The raw hue, for fills, dots and marks (non-text).
    pub fill: Rgba,
    /// A chip background: the hue at [`opacity::TINT`].
    pub bg: Rgba,
    /// A chip outline: the hue at [`opacity::OUTLINE`].
    pub line: Rgba,
}

/// Semantic colours, resolved from a theme preset.
#[derive(Clone, Debug, PartialEq)]
pub struct Roles {
    /// Content and terminal background.
    pub base: Rgba,
    /// Bars: masthead, tab bar, status bar, pane headers.
    pub bar: Rgba,
    /// Side panels.
    pub panel: Rgba,
    /// A raised surface: inputs, selected rows.
    pub raised: Rgba,
    /// Popovers, the palette, tooltips.
    pub overlay: Rgba,
    /// The modal scrim.
    pub scrim: Rgba,
    /// Separators and outlines.
    pub border: Rgba,
    /// A softened separator.
    pub border_soft: Rgba,
    /// Primary text (AAA where the preset allows).
    pub text: Rgba,
    /// Secondary text.
    pub text_2: Rgba,
    /// Muted text: metadata, labels.
    pub text_3: Rgba,
    /// Disabled text: at least 3:1, the legibility floor.
    pub text_off: Rgba,
    /// The accent, for fills and indicators.
    pub accent: Rgba,
    /// The accent as text.
    pub accent_text: Rgba,
    /// Text on a solid accent fill.
    pub on_accent: Rgba,
    /// The selected-row background (accent over the panel).
    pub selected: Rgba,
    /// A text selection.
    pub selection: Rgba,
    /// The focus ring (3:1 against every surface).
    pub focus_ring: Rgba,
    /// Hover wash (translucent; draw over any surface).
    pub hover: Rgba,
    /// Pressed wash.
    pub pressed: Rgba,
    /// Success.
    pub success: Tone,
    /// Warning, and an observer pane.
    pub warn: Tone,
    /// Error.
    pub error: Tone,
    /// Information.
    pub info: Tone,
    /// Teal: an interactive pane, the main worktree.
    pub teal: Tone,
    /// Purple: demo mode, a merged PR, feature worktrees.
    pub purple: Tone,
}

impl Roles {
    /// The surfaces text is drawn on, for contrast checks.
    pub fn surfaces(&self) -> [Rgba; 6] {
        [
            self.base,
            self.bar,
            self.panel,
            self.raised,
            self.overlay,
            self.selected,
        ]
    }

    /// Resolve the roles for `t`.
    pub fn new(t: &Theme) -> Self {
        let (base, bar, panel, raised, overlay) = (t.bg0, t.bg1, t.panel, t.panel2, t.panel2);
        let selected = mix(panel, t.accent, opacity::TINT);
        let surfaces = [base, bar, panel, raised, overlay, selected];
        let tone = |hue: Rgba| {
            // The chip text also sits on its own tinted background.
            let mut set = surfaces.to_vec();
            set.extend(surfaces.iter().map(|s| mix(*s, hue, opacity::TINT)));
            Tone {
                fg: ensure_contrast(hue, &set, 4.5),
                fill: hue,
                bg: alpha(hue, opacity::TINT),
                line: alpha(hue, opacity::OUTLINE),
            }
        };
        let accent_text = {
            let mut set = surfaces.to_vec();
            set.extend(surfaces.iter().map(|s| mix(*s, t.accent, opacity::TINT)));
            ensure_contrast(t.accent, &set, 4.5)
        };
        // A preset's secondary / tertiary / disabled greys are not always in
        // contrast order; the hierarchy is, so sort them by contrast.
        let mut muted = [t.dim, t.faint, t.ghost];
        muted.sort_by(|a, b| contrast(*b, t.bg0).total_cmp(&contrast(*a, t.bg0)));
        let white = Rgba::rgb8(255, 255, 255);
        let black = Rgba::rgb8(0, 0, 0);
        let on_accent = if contrast(white, t.accent) >= contrast(black, t.accent) {
            white
        } else {
            black
        };
        Self {
            base,
            bar,
            panel,
            raised,
            overlay,
            scrim: t.scrim,
            border: t.border,
            border_soft: alpha(t.border, opacity::SOFT),
            text: ensure_contrast(t.text, &surfaces, 7.0),
            text_2: ensure_contrast(muted[0], &surfaces, 5.5),
            text_3: ensure_contrast(muted[1], &surfaces, 4.5),
            text_off: ensure_contrast(muted[2], &surfaces, 3.0),
            accent: t.accent,
            accent_text,
            on_accent,
            selected,
            selection: alpha(t.accent, opacity::SELECTION),
            focus_ring: ensure_contrast(t.focus, &surfaces, 3.0),
            hover: alpha(t.text, opacity::HOVER),
            pressed: alpha(t.text, opacity::PRESSED),
            success: tone(t.green),
            warn: tone(t.amber),
            error: tone(t.red),
            info: tone(t.blue),
            teal: tone(t.teal),
            purple: tone(t.purple),
        }
    }
}

/// Spacing density: scales [`Tokens::sp`] only (sizes stay).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Density {
    /// 1.0.
    #[default]
    Comfortable,
    /// 0.85.
    Compact,
}

impl Density {
    fn factor(self) -> f32 {
        match self {
            Density::Comfortable => 1.0,
            Density::Compact => 0.85,
        }
    }
}

/// Tokens bound to a scale factor and a theme.
#[derive(Clone, Debug, PartialEq)]
pub struct Tokens {
    /// Device scale factor.
    pub scale: f32,
    /// Spacing density.
    pub density: Density,
    /// Collapse every animation to its end state.
    pub reduced_motion: bool,
    /// Resolved colours.
    pub roles: Roles,
}

impl Tokens {
    /// Tokens for `scale` and `theme`.
    pub fn new(scale: f32, theme: &Theme) -> Self {
        Self {
            scale,
            density: Density::default(),
            reduced_motion: false,
            roles: Roles::new(theme),
        }
    }

    /// A logical size in physical px, snapped to whole pixels.
    pub fn px(&self, logical: f32) -> f32 {
        (logical * self.scale).round()
    }

    /// A spacing token in physical px (density-scaled, snapped).
    pub fn sp(&self, logical: f32) -> f32 {
        (logical * self.scale * self.density.factor()).round()
    }

    /// A hairline: one logical px, at least one physical pixel.
    pub fn hair(&self) -> f32 {
        (border::HAIR * self.scale).round().max(1.0)
    }

    /// The focus ring's width.
    pub fn focus_w(&self) -> f32 {
        (border::FOCUS * self.scale).round().max(2.0)
    }

    /// The text style of a type step, in physical px.
    pub fn style(&self, t: Type) -> TextStyle {
        let s = t.spec();
        TextStyle {
            family: s.family,
            size_px: (s.size * self.scale).round(),
            bold: s.bold,
            italic: false,
        }
    }

    /// `style` in bold.
    pub fn style_bold(&self, t: Type) -> TextStyle {
        TextStyle {
            bold: true,
            ..self.style(t)
        }
    }

    /// A type step's line height in physical px.
    pub fn line(&self, t: Type) -> f32 {
        (t.spec().line * self.scale).round()
    }

    /// A motion's duration under the current setting.
    pub fn duration(&self, m: Motion) -> Duration {
        m.duration(self.reduced_motion)
    }

    /// The minimum hit-target side in physical px.
    pub fn min_hit(&self) -> f32 {
        (size::MIN_HIT * self.scale).round()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_proto::theme::PRESETS;

    fn all() -> Vec<(&'static str, Tokens)> {
        PRESETS
            .iter()
            .map(|n| (*n, Tokens::new(1.0, &Theme::preset(n).unwrap())))
            .collect()
    }

    #[test]
    fn spacing_is_a_four_pixel_scale() {
        for v in [
            space::XS,
            space::SM,
            space::MD,
            space::LG,
            space::XL,
            space::XXL,
            space::XXXL,
            space::HUGE,
        ] {
            assert_eq!(v % 4.0, 0.0, "{v}");
        }
        assert_eq!(space::XXS, 2.0);
        let t = Tokens::new(2.65, &Theme::default());
        assert_eq!(t.sp(space::MD), 32.0, "12 * 2.65 snapped");
        let c = Tokens {
            density: Density::Compact,
            ..t.clone()
        };
        assert!(c.sp(space::LG) < t.sp(space::LG));
        assert_eq!(
            c.px(size::ROW_GROUP),
            t.px(size::ROW_GROUP),
            "density scales spacing, not sizes"
        );
    }

    #[test]
    fn component_sizes_sit_on_the_grid() {
        for v in [
            size::MASTHEAD_H,
            size::TABBAR_H,
            size::STATUS_H,
            size::PANE_HEADER_H,
            size::SECTION_HEADER_H,
            size::ROW_GROUP,
            size::ROW_WORKTREE,
            size::ROW_SESSION,
            size::ICON_BUTTON,
            size::CHIP_H,
            size::CONTROL_H,
            size::PALETTE_INPUT_H,
            size::PALETTE_ITEM_H,
            size::MIN_HIT,
        ] {
            assert_eq!(v % 4.0, 0.0, "{v}");
        }
        assert_eq!(
            size::ICON_BUTTON + size::ICON_BUTTON_GAP,
            size::MIN_HIT,
            "icon buttons keep a 24 px pitch"
        );
    }

    #[test]
    fn every_type_step_fits_its_line() {
        for t in Type::ALL {
            let s = t.spec();
            assert!(s.line >= (s.size * 1.2).floor(), "{t:?}");
            assert_eq!(s.line % 2.0, 0.0, "{t:?} line height is even");
        }
        let tok = Tokens::new(1.0, &Theme::default());
        assert_eq!(tok.style(Type::Body).size_px, 13.0);
        assert!(tok.style(Type::Heading).bold);
        assert_eq!(tok.style(Type::Mono).family, FontFamily::Mono);
    }

    #[test]
    fn hairlines_stay_one_pixel_at_any_scale() {
        for s in [0.5, 1.0, 1.25, 1.5, 2.0, 2.65, 3.0] {
            let t = Tokens::new(s, &Theme::default());
            assert!(t.hair() >= 1.0 && t.hair() == t.hair().round(), "{s}");
            assert!(t.focus_w() >= 2.0);
        }
    }

    #[test]
    fn text_roles_meet_wcag_aa_on_every_surface_of_every_preset() {
        for (name, t) in all() {
            let r = &t.roles;
            let s = r.surfaces();
            for (what, c) in [
                ("text", r.text),
                ("text_2", r.text_2),
                ("text_3", r.text_3),
                ("accent_text", r.accent_text),
            ] {
                assert!(
                    worst_contrast(c, &s) >= 4.5 - 0.01,
                    "{name}: {what} {:.2}",
                    worst_contrast(c, &s)
                );
            }
            assert!(
                worst_contrast(r.text_off, &s) >= 3.0 - 0.01,
                "{name}: disabled {:.2}",
                worst_contrast(r.text_off, &s)
            );
            assert!(
                contrast(r.on_accent, r.accent) >= 4.5 - 0.01,
                "{name}: on_accent"
            );
        }
    }

    #[test]
    fn state_hues_read_as_text_and_on_their_own_chip() {
        for (name, t) in all() {
            let r = &t.roles;
            let s = r.surfaces();
            for (what, tone) in [
                ("success", r.success),
                ("warn", r.warn),
                ("error", r.error),
                ("info", r.info),
                ("teal", r.teal),
                ("purple", r.purple),
            ] {
                assert!(
                    worst_contrast(tone.fg, &s) >= 4.49,
                    "{name}: {what} on surfaces"
                );
                for surface in s {
                    let chip = mix(surface, tone.fill, opacity::TINT);
                    assert!(
                        contrast(tone.fg, chip) >= 4.49,
                        "{name}: {what} on its tint over a surface: {:.2}",
                        contrast(tone.fg, chip)
                    );
                }
            }
        }
    }

    #[test]
    fn the_focus_ring_is_visible_against_every_surface() {
        for (name, t) in all() {
            assert!(
                worst_contrast(t.roles.focus_ring, &t.roles.surfaces()) >= 3.0 - 0.01,
                "{name}"
            );
        }
    }

    #[test]
    fn the_text_hierarchy_never_inverts() {
        for (name, t) in all() {
            let r = &t.roles;
            let on = |c| contrast(c, r.base);
            assert!(on(r.text) >= on(r.text_2) - 0.01, "{name}");
            assert!(on(r.text_2) >= on(r.text_3) - 0.01, "{name}");
            assert!(on(r.text_3) >= on(r.text_off) - 0.01, "{name}");
        }
    }

    #[test]
    fn a_passing_colour_is_returned_unchanged_and_a_failing_one_moves_minimally() {
        let dark = Rgba::rgb8(10, 10, 12);
        let white = Rgba::rgb8(255, 255, 255);
        assert_eq!(ensure_contrast(white, &[dark], 4.5), white);
        let grey = Rgba::rgb8(40, 40, 44);
        let fixed = ensure_contrast(grey, &[dark], 4.5);
        assert!(contrast(fixed, dark) >= 4.5);
        assert!(
            contrast(fixed, dark) < 6.0,
            "moved only as far as needed: {:.2}",
            contrast(fixed, dark)
        );
        // On a light surface it moves toward black.
        let light = Rgba::rgb8(250, 250, 250);
        let fixed = ensure_contrast(Rgba::rgb8(200, 200, 200), &[light], 4.5);
        assert!(luminance(fixed) < luminance(Rgba::rgb8(200, 200, 200)));
    }

    #[test]
    fn contrast_matches_the_wcag_definition() {
        let b = Rgba::rgb8(0, 0, 0);
        let w = Rgba::rgb8(255, 255, 255);
        assert!((contrast(b, w) - 21.0).abs() < 0.01);
        assert!((contrast(w, w) - 1.0).abs() < 1e-4);
    }

    #[test]
    fn easings_start_at_zero_end_at_one_and_never_overshoot() {
        for e in [
            Easing::Linear,
            Easing::EaseOut,
            Easing::EaseOutCubic,
            Easing::EaseInOut,
            Easing::Spring,
        ] {
            assert_eq!(e.apply(0.0), 0.0, "{e:?}");
            assert_eq!(e.apply(1.0), 1.0, "{e:?}");
            let mut prev = 0.0;
            for i in 0..=100 {
                let v = e.apply(i as f32 / 100.0);
                assert!((0.0..=1.0).contains(&v), "{e:?} {v}");
                assert!(v >= prev - 1e-6, "{e:?} is monotonic");
                prev = v;
            }
        }
    }

    #[test]
    fn reduced_motion_zeroes_every_duration() {
        let mut t = Tokens::new(1.0, &Theme::default());
        assert_eq!(t.duration(motion::HOVER_IN), Duration::from_millis(80));
        t.reduced_motion = true;
        for m in [
            motion::HOVER_IN,
            motion::HOVER_OUT,
            motion::PRESS,
            motion::PANEL_SNAP,
            motion::PALETTE_OPEN,
            motion::TOAST_IN,
            motion::TOAST_OUT,
        ] {
            assert_eq!(t.duration(m), Duration::ZERO);
        }
    }

    #[test]
    fn the_layer_order_is_strict() {
        let order = [
            z::CHROME,
            z::PANE,
            z::PANE_TOP,
            z::MENU,
            z::SCRIM,
            z::MODAL,
            z::TOAST,
            z::TOOLTIP,
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]));
        const {
            assert!(
                Elevation::E1.blur < Elevation::E2.blur && Elevation::E2.blur < Elevation::E3.blur
            );
            assert!(
                Elevation::E1.alpha < Elevation::E2.alpha
                    && Elevation::E2.alpha < Elevation::E3.alpha
            );
        }
    }
}
