//! The settings surface's state and its pure decisions: which rows each tab
//! has, what a key or a click does to a value, and the theme picker's live
//! preview.
//!
//! The values belong to the app (and, persisted, to the client's config file
//! or `localStorage`); this module only turns "step this row up" into a
//! [`Change`] the app applies. Every change is applied the moment it is made
//! and saved, except a theme chosen with the arrow keys, which is a preview:
//! Enter (or a click) keeps it, Esc puts the previous theme back.

use thegn_gfx::{LatencyMode, Rgba};

use super::keys::OKey;
use crate::theme::Theme;

/// The terminal font's bounds, logical px. The same range the zoom actions
/// clamp to (`app::MONO_PX_RANGE`).
pub const FONT_MIN: f32 = 7.0;
/// See [`FONT_MIN`].
pub const FONT_MAX: f32 = 36.0;

/// A page of the settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tab {
    /// The theme picker.
    Theme,
    /// Size, latency, motion.
    Display,
    /// Cursor, selection and clipboard behaviour.
    Terminal,
    /// Who gets the keys.
    Keyboard,
}

impl Tab {
    /// Every tab, in order.
    pub const ALL: [Tab; 4] = [Tab::Theme, Tab::Display, Tab::Terminal, Tab::Keyboard];

    /// The tab's title.
    pub fn label(self) -> &'static str {
        match self {
            Self::Theme => "Theme",
            Self::Display => "Display",
            Self::Terminal => "Terminal",
            Self::Keyboard => "Keyboard",
        }
    }

    fn index(self) -> usize {
        Self::ALL.iter().position(|t| *t == self).unwrap_or(0)
    }
}

/// One setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SettingId {
    /// Terminal font size.
    FontSize,
    /// Bundled terminal monospace face (informational when only one exists).
    FontFace,
    /// Frame latency mode.
    Latency,
    /// Animations land at once.
    ReducedMotion,
    /// High-contrast palette variant.
    HighContrast,
    /// A blinking cursor blinks (off: always steady).
    CursorBlink,
    /// Copy a selection when the button is released.
    CopyOnSelect,
    /// A program may set the system clipboard (OSC 52).
    Osc52Write,
    /// App chords win over a program in an interactive pane.
    AppFirst,
    /// Option sends Meta (macOS).
    OptionAsMeta,
}

/// The values the rows show (and what [`adjust`] steps from).
#[derive(Clone, Debug, PartialEq)]
pub struct Values {
    /// The theme in force.
    pub theme: String,
    /// Terminal font size, logical px.
    pub font_px: f32,
    /// The selected terminal monospaced family.
    pub font_family: String,
    /// Frame latency mode.
    pub latency: LatencyMode,
    /// Reduced motion.
    pub reduced_motion: bool,
    /// High-contrast palette variant.
    pub high_contrast: bool,
    /// A requested blinking cursor blinks.
    pub cursor_blink: bool,
    /// Copy on select.
    pub copy_on_select: bool,
    /// OSC 52 clipboard writes allowed.
    pub osc52_write: bool,
    /// App keys first.
    pub app_first: bool,
    /// Option as Meta.
    pub option_as_meta: bool,
}

impl Default for Values {
    fn default() -> Self {
        Self {
            theme: "prism".into(),
            font_px: 14.0,
            font_family: "DejaVu Sans Mono".into(),
            latency: LatencyMode::Balanced,
            reduced_motion: false,
            high_contrast: false,
            cursor_blink: true,
            copy_on_select: false,
            osc52_write: false,
            app_first: false,
            option_as_meta: false,
        }
    }
}

/// How a row's control looks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Control {
    /// A switch.
    Toggle(bool),
    /// A value with a step down and a step up.
    Choice {
        /// What it says.
        value: String,
        /// Stepping down does something.
        can_dec: bool,
        /// Stepping up does something.
        can_inc: bool,
    },
}

/// One row of a tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// Which setting.
    pub id: SettingId,
    /// Its name.
    pub label: &'static str,
    /// One line on what it does.
    pub help: &'static str,
    /// A warning shown beside it (security-relevant switches).
    pub caution: Option<&'static str>,
    /// The control.
    pub control: Control,
}

/// The latency modes, in the order a step goes.
const LATENCIES: [(LatencyMode, &str); 3] = [
    (LatencyMode::LowLatency, "Low latency"),
    (LatencyMode::Balanced, "Balanced"),
    (LatencyMode::PowerSaver, "Power saver"),
];

/// The name a latency mode shows under.
pub fn latency_label(m: LatencyMode) -> &'static str {
    LATENCIES
        .iter()
        .find(|(l, _)| *l == m)
        .map_or("Balanced", |(_, n)| n)
}

fn row(id: SettingId, label: &'static str, help: &'static str, control: Control) -> Row {
    Row {
        id,
        label,
        help,
        caution: None,
        control,
    }
}

/// The rows of a tab (the theme tab has none: it is a list of presets).
pub fn rows(tab: Tab, v: &Values) -> Vec<Row> {
    match tab {
        Tab::Theme => Vec::new(),
        Tab::Display => vec![
            row(
                SettingId::FontSize,
                "Terminal font size",
                "The size of the terminal text. Ctrl+= and Ctrl+- change it too.",
                Control::Choice {
                    value: format!("{:.0} px", v.font_px),
                    can_dec: v.font_px > FONT_MIN,
                    can_inc: v.font_px < FONT_MAX,
                },
            ),
            row(
                SettingId::FontFace,
                "Terminal font face",
                "Use Switch font in the command palette to choose a monospaced face.",
                Control::Choice {
                    value: v.font_family.clone(),
                    can_dec: false,
                    can_inc: false,
                },
            ),
            row(
                SettingId::Latency,
                "Frame latency",
                "Low latency presents as fast as possible; power saver caps the frame rate.",
                Control::Choice {
                    value: latency_label(v.latency).into(),
                    can_dec: v.latency != LatencyMode::LowLatency,
                    can_inc: v.latency != LatencyMode::PowerSaver,
                },
            ),
            row(
                SettingId::ReducedMotion,
                "Reduced motion",
                "Animations land at once and arm no timer.",
                Control::Toggle(v.reduced_motion),
            ),
            row(
                SettingId::HighContrast,
                "High contrast",
                "Strengthen text and focus colours for the active palette.",
                Control::Toggle(v.high_contrast),
            ),
        ],
        Tab::Terminal => vec![
            row(
                SettingId::CursorBlink,
                "Blinking cursor",
                "Honour a program's request for a blinking cursor; off keeps it steady.",
                Control::Toggle(v.cursor_blink),
            ),
            row(
                SettingId::CopyOnSelect,
                "Copy on select",
                "Copy a selection to the clipboard when the mouse button is released.",
                Control::Toggle(v.copy_on_select),
            ),
            Row {
                caution: Some(
                    "Terminal output is untrusted: a program could replace your clipboard.",
                ),
                ..row(
                    SettingId::Osc52Write,
                    "Let programs set the clipboard",
                    "Allow OSC 52 clipboard writes from the terminal.",
                    Control::Toggle(v.osc52_write),
                )
            },
        ],
        Tab::Keyboard => vec![
            row(
                SettingId::AppFirst,
                "App keys first",
                "F1, Ctrl+K and the other chords the app shares with terminal programs go to the app, not the program. Off: the program wins while a pane is typing.",
                Control::Toggle(v.app_first),
            ),
            row(
                SettingId::OptionAsMeta,
                "Option sends Meta",
                "macOS: the Option key types Alt sequences instead of its special characters.",
                Control::Toggle(v.option_as_meta),
            ),
        ],
    }
}

/// How a row is stepped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Flip a switch; cycle a choice upward.
    Toggle,
    /// Increase (a switch: turn on).
    Inc,
    /// Decrease (a switch: turn off).
    Dec,
}

/// A change to apply.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    /// Use this theme.
    Theme(String),
    /// Terminal font size.
    FontPx(f32),
    /// Frame latency.
    Latency(LatencyMode),
    /// Reduced motion.
    ReducedMotion(bool),
    /// High contrast.
    HighContrast(bool),
    /// Cursor blink.
    CursorBlink(bool),
    /// Copy on select.
    CopyOnSelect(bool),
    /// OSC 52 writes.
    Osc52Write(bool),
    /// App keys first.
    AppFirst(bool),
    /// Option as Meta.
    OptionAsMeta(bool),
}

/// What stepping `id` by `step` does from `v`; `None` when nothing changes
/// (a bound reached).
pub fn adjust(id: SettingId, step: Step, v: &Values) -> Option<Change> {
    let flag = |cur: bool| match step {
        Step::Toggle => !cur,
        Step::Inc => true,
        Step::Dec => false,
    };
    let change = match id {
        SettingId::FontFace => return None,
        SettingId::FontSize => {
            let next = match step {
                Step::Dec => v.font_px - 1.0,
                _ => v.font_px + 1.0,
            };
            Change::FontPx(next.clamp(FONT_MIN, FONT_MAX))
        }
        SettingId::Latency => {
            let at = LATENCIES
                .iter()
                .position(|(l, _)| *l == v.latency)
                .unwrap_or(1);
            let to = match step {
                Step::Dec => at.saturating_sub(1),
                Step::Inc => (at + 1).min(LATENCIES.len() - 1),
                Step::Toggle => (at + 1) % LATENCIES.len(),
            };
            Change::Latency(LATENCIES[to].0)
        }
        SettingId::ReducedMotion => Change::ReducedMotion(flag(v.reduced_motion)),
        SettingId::HighContrast => Change::HighContrast(flag(v.high_contrast)),
        SettingId::CursorBlink => Change::CursorBlink(flag(v.cursor_blink)),
        SettingId::CopyOnSelect => Change::CopyOnSelect(flag(v.copy_on_select)),
        SettingId::Osc52Write => Change::Osc52Write(flag(v.osc52_write)),
        SettingId::AppFirst => Change::AppFirst(flag(v.app_first)),
        SettingId::OptionAsMeta => Change::OptionAsMeta(flag(v.option_as_meta)),
    };
    let same = match &change {
        Change::FontPx(p) => (*p - v.font_px).abs() < 0.01,
        Change::Latency(l) => *l == v.latency,
        Change::ReducedMotion(b) => *b == v.reduced_motion,
        Change::HighContrast(b) => *b == v.high_contrast,
        Change::CursorBlink(b) => *b == v.cursor_blink,
        Change::CopyOnSelect(b) => *b == v.copy_on_select,
        Change::Osc52Write(b) => *b == v.osc52_write,
        Change::AppFirst(b) => *b == v.app_first,
        Change::OptionAsMeta(b) => *b == v.option_as_meta,
        Change::Theme(t) => *t == v.theme,
    };
    (!same).then_some(change)
}

/// A preset's colours, for its row in the picker.
#[derive(Clone, Debug, PartialEq)]
pub struct Swatch {
    /// Deepest background.
    pub bg: Rgba,
    /// Panel.
    pub panel: Rgba,
    /// Accent.
    pub accent: Rgba,
    /// Primary text.
    pub text: Rgba,
    /// Red, amber, green, teal, blue, magenta.
    pub hues: [Rgba; 6],
}

/// One preset of the picker.
#[derive(Clone, Debug, PartialEq)]
pub struct ThemeEntry {
    /// The preset's name.
    pub name: String,
    /// Its colours.
    pub swatch: Swatch,
    /// Made in the theme builder rather than built in.
    pub custom: bool,
}

/// The picker row of `name`, a theme resolved to `t`.
fn entry(name: &str, t: &Theme, custom: bool) -> ThemeEntry {
    ThemeEntry {
        name: name.to_string(),
        swatch: Swatch {
            bg: t.bg0,
            panel: t.panel,
            accent: t.accent,
            text: t.text,
            hues: [t.red, t.amber, t.green, t.teal, t.blue, t.magenta],
        },
        custom,
    }
}

/// Every `thegn_proto::theme` preset with its swatch.
pub fn theme_entries() -> Vec<ThemeEntry> {
    thegn_proto::theme::PRESETS
        .iter()
        .filter_map(|name| Some(entry(name, &Theme::preset(name)?, false)))
        .collect()
}

/// What a key or click asks of the app.
#[derive(Clone, Debug, PartialEq)]
pub enum Out {
    /// Nothing more.
    None,
    /// Close the surface.
    Close,
    /// Show this theme without keeping it.
    Preview(String),
    /// Apply and save this.
    Apply(Change),
}

/// The settings surface.
#[derive(Clone, Debug)]
pub struct SettingsState {
    /// The tab shown.
    pub tab: Tab,
    /// The selected row of a value tab.
    pub row: usize,
    /// The theme picker's presets.
    pub themes: Vec<ThemeEntry>,
    /// The selected preset.
    pub theme_sel: usize,
    /// The first visible preset.
    pub theme_top: usize,
    /// The theme last kept (what Esc goes back to).
    pub committed: String,
    /// Bumps on every change the painter must see.
    pub rev: u64,
}

impl SettingsState {
    /// The settings opened on `tab` over `current` values.
    pub fn open(tab: Tab, current: &str) -> Self {
        let themes = theme_entries();
        let theme_sel = themes.iter().position(|t| t.name == current).unwrap_or(0);
        Self {
            tab,
            row: 0,
            themes,
            theme_sel,
            theme_top: 0,
            committed: current.to_string(),
            rev: 0,
        }
    }

    /// The picker with `customs` (themes made in the builder) listed after the
    /// presets, the cursor staying on the theme in force.
    pub fn with_customs(mut self, customs: &[crate::theme::CustomTheme]) -> Self {
        self.themes.extend(
            customs
                .iter()
                .filter_map(|c| Some(entry(&c.name, &Theme::custom(c)?, true))),
        );
        if let Some(at) = self.themes.iter().position(|t| t.name == self.committed) {
            self.theme_sel = at;
        }
        self
    }

    /// The name of the preset under the selection.
    pub fn selected_theme(&self) -> Option<&str> {
        self.themes.get(self.theme_sel).map(|t| t.name.as_str())
    }

    /// Whether the theme shown differs from the one kept.
    pub fn previewing(&self) -> bool {
        self.selected_theme().is_some_and(|t| t != self.committed)
    }

    /// Switch tabs (clamped to the row count of the new tab).
    pub fn set_tab(&mut self, tab: Tab, v: &Values) {
        self.tab = tab;
        self.row = self.row.min(rows(tab, v).len().saturating_sub(1));
        self.rev += 1;
    }

    fn cycle_tab(&mut self, delta: isize, v: &Values) {
        let n = Tab::ALL.len() as isize;
        let to = (self.tab.index() as isize + delta).rem_euclid(n) as usize;
        self.set_tab(Tab::ALL[to], v);
    }

    fn keep_theme_visible(&mut self, rows: usize) {
        let rows = rows.max(1);
        if self.theme_sel < self.theme_top {
            self.theme_top = self.theme_sel;
        } else if self.theme_sel >= self.theme_top + rows {
            self.theme_top = self.theme_sel + 1 - rows;
        }
        self.theme_top = self.theme_top.min(self.themes.len().saturating_sub(rows));
    }

    /// Select preset `i` and preview it.
    pub fn pick_theme(&mut self, i: usize, rows: usize) -> Out {
        if self.themes.is_empty() {
            return Out::None;
        }
        self.theme_sel = i.min(self.themes.len() - 1);
        self.keep_theme_visible(rows);
        self.rev += 1;
        Out::Preview(self.themes[self.theme_sel].name.clone())
    }

    /// Keep the previewed theme.
    pub fn commit_theme(&mut self) -> Out {
        match self.selected_theme() {
            Some(name) => {
                let name = name.to_string();
                self.committed.clone_from(&name);
                self.rev += 1;
                Out::Apply(Change::Theme(name))
            }
            None => Out::None,
        }
    }

    /// Scroll the preset list without moving the selection (the wheel).
    pub fn scroll_themes(&mut self, delta: isize, rows: usize) {
        let max = self.themes.len().saturating_sub(rows.max(1));
        self.theme_top = (self.theme_top as isize + delta).clamp(0, max as isize) as usize;
        self.rev += 1;
    }

    /// Select value row `i`.
    pub fn select_row(&mut self, i: usize, v: &Values) {
        self.row = i.min(rows(self.tab, v).len().saturating_sub(1));
        self.rev += 1;
    }

    /// Step the selected (or given) value row.
    pub fn step_row(&mut self, i: usize, step: Step, v: &Values) -> Out {
        self.select_row(i, v);
        let rows = rows(self.tab, v);
        rows.get(self.row)
            .and_then(|r| adjust(r.id, step, v))
            .map_or(Out::None, Out::Apply)
    }

    /// Leave: a theme still only previewed is put back.
    pub fn close(&mut self) -> Out {
        if self.previewing() {
            Out::Preview(self.committed.clone())
        } else {
            Out::Close
        }
    }

    /// One key. `theme_rows` is how many presets are visible at once.
    pub fn key(&mut self, k: OKey, v: &Values, theme_rows: usize) -> Out {
        let n_rows = rows(self.tab, v).len();
        match (self.tab, k) {
            (_, OKey::Close) => {
                // A previewed theme goes back first; a second Esc closes.
                let out = self.close();
                if out == Out::Close {
                    out
                } else {
                    self.revert_preview(out)
                }
            }
            (_, OKey::Tab) => {
                self.cycle_tab(1, v);
                Out::None
            }
            (_, OKey::BackTab) => {
                self.cycle_tab(-1, v);
                Out::None
            }
            (Tab::Theme, OKey::Up) => self.pick_theme(self.theme_sel.saturating_sub(1), theme_rows),
            (Tab::Theme, OKey::Down) => self.pick_theme(self.theme_sel + 1, theme_rows),
            (Tab::Theme, OKey::PageUp) => {
                self.pick_theme(self.theme_sel.saturating_sub(theme_rows.max(1)), theme_rows)
            }
            (Tab::Theme, OKey::PageDown) => {
                self.pick_theme(self.theme_sel + theme_rows.max(1), theme_rows)
            }
            (Tab::Theme, OKey::Top) => self.pick_theme(0, theme_rows),
            (Tab::Theme, OKey::Bottom) => self.pick_theme(usize::MAX, theme_rows),
            (Tab::Theme, OKey::Enter | OKey::Space) => self.commit_theme(),
            (Tab::Theme, OKey::Left) => {
                self.cycle_tab(-1, v);
                Out::None
            }
            (Tab::Theme, OKey::Right) => {
                self.cycle_tab(1, v);
                Out::None
            }
            (_, OKey::Up) => {
                self.select_row(self.row.saturating_sub(1), v);
                Out::None
            }
            (_, OKey::Down) => {
                self.select_row(self.row + 1, v);
                Out::None
            }
            (_, OKey::Top) => {
                self.select_row(0, v);
                Out::None
            }
            (_, OKey::Bottom) => {
                self.select_row(n_rows.saturating_sub(1), v);
                Out::None
            }
            (_, OKey::Enter | OKey::Space) => self.step_row(self.row, Step::Toggle, v),
            (_, OKey::Right) => self.step_row(self.row, Step::Inc, v),
            (_, OKey::Left) => self.step_row(self.row, Step::Dec, v),
            _ => Out::None,
        }
    }

    /// After a preview was reverted the surface stays open (the caller shows
    /// the committed theme again); the selection follows it.
    fn revert_preview(&mut self, out: Out) -> Out {
        if let Some(i) = self.themes.iter().position(|t| t.name == self.committed) {
            self.theme_sel = i;
        }
        self.rev += 1;
        out
    }

    /// Hash everything the painter shows.
    pub fn hash_into(&self, h: &mut crate::ui::hash::InputHasher) {
        h.put(&self.rev)
            .put(&self.tab)
            .put(&self.row)
            .put(&self.theme_sel)
            .put(&self.theme_top)
            .put(&self.committed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v() -> Values {
        Values::default()
    }

    #[test]
    fn every_tab_but_the_themes_has_rows_and_every_setting_is_on_exactly_one_tab() {
        let mut seen = Vec::new();
        for tab in Tab::ALL {
            let r = rows(tab, &v());
            assert_eq!(r.is_empty(), tab == Tab::Theme, "{tab:?}");
            for row in r {
                assert!(!row.label.is_empty() && !row.help.is_empty());
                assert!(!seen.contains(&row.id), "{:?} twice", row.id);
                seen.push(row.id);
            }
        }
        assert_eq!(seen.len(), 10, "every setting is reachable: {seen:?}");
    }

    #[test]
    fn toggles_flip_set_and_report_no_change_when_already_there() {
        let d = v();
        assert_eq!(
            adjust(SettingId::AppFirst, Step::Toggle, &d),
            Some(Change::AppFirst(true))
        );
        assert_eq!(
            adjust(SettingId::AppFirst, Step::Dec, &d),
            None,
            "already off"
        );
        assert_eq!(
            adjust(SettingId::AppFirst, Step::Inc, &d),
            Some(Change::AppFirst(true))
        );
        assert_eq!(
            adjust(SettingId::CursorBlink, Step::Toggle, &d),
            Some(Change::CursorBlink(false)),
            "blinking is the default"
        );
        let on = Values {
            osc52_write: true,
            ..v()
        };
        assert_eq!(
            adjust(SettingId::Osc52Write, Step::Toggle, &on),
            Some(Change::Osc52Write(false))
        );
        assert_eq!(
            adjust(SettingId::HighContrast, Step::Toggle, &d),
            Some(Change::HighContrast(true))
        );
    }

    #[test]
    fn the_font_steps_by_a_pixel_and_stops_at_its_bounds() {
        let d = v();
        assert_eq!(
            adjust(SettingId::FontSize, Step::Inc, &d),
            Some(Change::FontPx(15.0))
        );
        assert_eq!(
            adjust(SettingId::FontSize, Step::Dec, &d),
            Some(Change::FontPx(13.0))
        );
        assert_eq!(
            adjust(
                SettingId::FontSize,
                Step::Dec,
                &Values {
                    font_px: FONT_MIN,
                    ..v()
                }
            ),
            None
        );
        assert_eq!(
            adjust(
                SettingId::FontSize,
                Step::Inc,
                &Values {
                    font_px: FONT_MAX,
                    ..v()
                }
            ),
            None
        );
        let row = rows(
            Tab::Display,
            &Values {
                font_px: FONT_MAX,
                ..v()
            },
        )
        .remove(0);
        assert_eq!(
            row.control,
            Control::Choice {
                value: "36 px".into(),
                can_dec: true,
                can_inc: false
            }
        );
    }

    #[test]
    fn selected_monospace_face_is_reported_without_a_step_control() {
        let values = Values {
            font_family: "Example Mono".into(),
            ..v()
        };
        let rows = rows(Tab::Display, &values);
        let row = rows.iter().find(|r| r.id == SettingId::FontFace).unwrap();
        assert_eq!(row.label, "Terminal font face");
        assert_eq!(
            row.control,
            Control::Choice {
                value: "Example Mono".into(),
                can_dec: false,
                can_inc: false,
            }
        );
        assert_eq!(adjust(SettingId::FontFace, Step::Toggle, &v()), None);
    }

    #[test]
    fn latency_steps_through_its_three_modes_and_a_toggle_cycles() {
        let mut m = v();
        assert_eq!(
            adjust(SettingId::Latency, Step::Dec, &m),
            Some(Change::Latency(LatencyMode::LowLatency))
        );
        assert_eq!(
            adjust(SettingId::Latency, Step::Inc, &m),
            Some(Change::Latency(LatencyMode::PowerSaver))
        );
        m.latency = LatencyMode::PowerSaver;
        assert_eq!(adjust(SettingId::Latency, Step::Inc, &m), None);
        assert_eq!(
            adjust(SettingId::Latency, Step::Toggle, &m),
            Some(Change::Latency(LatencyMode::LowLatency)),
            "a toggle wraps"
        );
        assert_eq!(latency_label(LatencyMode::LowLatency), "Low latency");
    }

    #[test]
    fn the_picker_lists_every_preset_and_starts_on_the_current_one() {
        let s = SettingsState::open(Tab::Theme, "nord");
        assert_eq!(
            s.themes.len(),
            thegn_proto::theme::PRESETS.len(),
            "all presets, none dropped"
        );
        assert_eq!(s.selected_theme(), Some("nord"));
        assert!(!s.previewing());
        let unknown = SettingsState::open(Tab::Theme, "no-such");
        assert_eq!(unknown.theme_sel, 0);
        assert!(
            s.themes.iter().all(|t| t.swatch.bg != t.swatch.text),
            "{:?}",
            s.themes[0]
        );
    }

    #[test]
    fn saved_themes_are_listed_after_the_presets_and_selectable_like_them() {
        let custom = crate::theme::CustomTheme {
            name: "dusk".into(),
            base: "nord".into(),
            colors: vec![(crate::theme::Role::Bg0, Rgba::rgb8(1, 2, 3))],
        };
        let broken = crate::theme::CustomTheme {
            name: "lost".into(),
            base: "no-such".into(),
            colors: vec![],
        };
        let s = SettingsState::open(Tab::Theme, "dusk").with_customs(&[custom.clone(), broken]);
        assert_eq!(
            s.themes.len(),
            thegn_proto::theme::PRESETS.len() + 1,
            "a theme whose base is gone is not offered"
        );
        let at = s.themes.iter().position(|t| t.name == "dusk").unwrap();
        assert!(s.themes[at].custom && !s.themes[0].custom);
        assert_eq!(s.themes[at].swatch.bg, Rgba::rgb8(1, 2, 3));
        assert_eq!(
            (s.selected_theme(), s.theme_sel),
            (Some("dusk"), at),
            "the cursor starts on the one in use"
        );
        assert!(!s.previewing());
        let plain = SettingsState::open(Tab::Theme, "prism").with_customs(&[custom]);
        assert_eq!(plain.selected_theme(), Some("prism"));
    }

    #[test]
    fn arrows_preview_enter_keeps_and_esc_puts_the_old_theme_back() {
        let d = v();
        let mut s = SettingsState::open(Tab::Theme, "prism");
        let out = s.key(OKey::Down, &d, 6);
        let Out::Preview(name) = out else {
            panic!("{out:?}")
        };
        assert_eq!(name, s.themes[1].name);
        assert!(s.previewing());
        // Esc reverts the preview and stays open; the next one closes.
        assert_eq!(s.key(OKey::Close, &d, 6), Out::Preview("prism".into()));
        assert_eq!(
            s.selected_theme(),
            Some("prism"),
            "the picker follows the revert"
        );
        assert_eq!(s.key(OKey::Close, &d, 6), Out::Close);
        // Enter keeps it.
        s.key(OKey::Down, &d, 6);
        let kept = s.themes[1].name.clone();
        assert_eq!(
            s.key(OKey::Enter, &d, 6),
            Out::Apply(Change::Theme(kept.clone()))
        );
        assert!(!s.previewing());
        assert_eq!(
            s.key(OKey::Close, &d, 6),
            Out::Close,
            "a kept theme closes at once"
        );
    }

    #[test]
    fn the_theme_list_clamps_and_scrolls_to_keep_the_selection_visible() {
        let d = v();
        let mut s = SettingsState::open(Tab::Theme, "prism");
        let n = s.themes.len();
        s.key(OKey::Bottom, &d, 5);
        assert_eq!((s.theme_sel, s.theme_top), (n - 1, n - 5));
        s.key(OKey::Down, &d, 5);
        assert_eq!(s.theme_sel, n - 1, "no wrap");
        s.key(OKey::PageUp, &d, 5);
        assert_eq!(s.theme_sel, n - 6);
        s.key(OKey::Top, &d, 5);
        assert_eq!((s.theme_sel, s.theme_top), (0, 0));
        s.scroll_themes(3, 5);
        assert_eq!(
            (s.theme_sel, s.theme_top),
            (0, 3),
            "the wheel scrolls the window only"
        );
        s.scroll_themes(-100, 5);
        assert_eq!(s.theme_top, 0);
    }

    #[test]
    fn tab_cycles_the_tabs_and_rows_follow_keys_on_value_tabs() {
        let d = v();
        let mut s = SettingsState::open(Tab::Theme, "prism");
        s.key(OKey::Tab, &d, 5);
        assert_eq!(s.tab, Tab::Display);
        s.key(OKey::BackTab, &d, 5);
        s.key(OKey::BackTab, &d, 5);
        assert_eq!(s.tab, Tab::Keyboard, "wraps backwards");
        s.key(OKey::Tab, &d, 5);
        assert_eq!(s.tab, Tab::Theme);
        s.set_tab(Tab::Display, &d);
        for _ in 0..4 {
            s.key(OKey::Down, &d, 5);
        }
        assert_eq!(s.row, 4, "clamped to the last row");
        assert_eq!(
            s.key(OKey::Space, &d, 5),
            Out::Apply(Change::HighContrast(true)),
            "the last Display row is high contrast"
        );
        // Space toggles reduced motion (the third Display row); Right/Left set it.
        s.key(OKey::Up, &d, 5);
        assert_eq!(
            s.key(OKey::Space, &d, 5),
            Out::Apply(Change::ReducedMotion(true))
        );
        assert_eq!(s.key(OKey::Left, &d, 5), Out::None, "already off");
        s.key(OKey::Top, &d, 5);
        assert_eq!(s.key(OKey::Right, &d, 5), Out::Apply(Change::FontPx(15.0)));
        assert_eq!(s.key(OKey::Close, &d, 5), Out::Close);
    }

    #[test]
    fn a_tab_with_fewer_rows_clamps_the_selected_row() {
        let d = v();
        let mut s = SettingsState::open(Tab::Display, "prism");
        s.select_row(2, &d);
        s.set_tab(Tab::Keyboard, &d);
        assert_eq!(s.row, 1, "the keyboard tab has two rows");
    }

    #[test]
    fn a_click_can_step_a_given_row_and_select_it() {
        let d = v();
        let mut s = SettingsState::open(Tab::Terminal, "prism");
        let out = s.step_row(1, Step::Toggle, &d);
        assert_eq!(out, Out::Apply(Change::CopyOnSelect(true)));
        assert_eq!(s.row, 1);
    }
}
