//! The theme builder's model: a draft theme edited role by role, with the
//! contrast of every role against the surfaces it is drawn on.
//!
//! Nothing here touches the app: [`Builder`] holds the draft and the text of
//! the two fields (a role's hex value and the name to save under), and every
//! decision (is this hex valid, how legible is this role, what would be saved)
//! is a pure function, so it is tested without a window. The overlay
//! (`app::theme_builder_ops`) applies the draft to the app as a live preview and
//! puts the original back unless the theme was saved.

use thegn_gfx::Rgba;
use thegn_proto::theme::PRESETS;

use crate::theme::{CustomTheme, Role, Theme, custom_name_problem, hex, parse_hex};
use crate::ui::hash::InputHasher;
use crate::ui::text_input::{Edit, TextInput};
use crate::ui::tokens::{contrast, worst_contrast};

/// The overlay's layout numbers (logical px unless a ratio), kept here because
/// the view may not spell a size.
pub mod layout {
    /// A box this wide shows the base picker and Reset beside the name field.
    pub const WIDE: f32 = 560.0;
    /// The base name's chip: narrowest and widest.
    pub const BASE_MIN: f32 = 96.0;
    /// The widest base chip.
    pub const BASE_MAX: f32 = 176.0;
    /// A swatch is this many times as wide as it is tall.
    pub const SWATCH_ASPECT: f32 = 1.6;
    /// The share of a row's free width the role name takes.
    pub const LABEL_FRAC: f32 = 0.32;
    /// The share the hex value (and its nudge buttons) takes.
    pub const HEX_FRAC: f32 = 0.32;
    /// A hex column this wide has room for the lighter and darker buttons.
    pub const NUDGE_ROOM: f32 = 150.0;
    /// A contrast column this wide has room for the full verdict.
    pub const VERDICT_ROOM: f32 = 150.0;
}

/// WCAG AA contrast for text.
pub const AA_TEXT: f32 = 4.5;
/// WCAG AA contrast for a non-text mark (a border, a focus ring, an icon).
pub const AA_NON_TEXT: f32 = 3.0;

/// How much a nudge changes every channel, and the larger step.
pub const NUDGE: i16 = 4;
/// The larger nudge (Shift).
pub const NUDGE_BIG: i16 = 16;

/// What a role has to achieve to be legible.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Need {
    /// Drawn as text on the surfaces: AA for text.
    Text,
    /// Drawn as a line or a mark on the surfaces: AA for non-text.
    NonText,
    /// A surface itself: judged by how legible the primary text is on it.
    Surface,
}

/// What `role` has to achieve.
pub fn need(role: Role) -> Need {
    match role {
        Role::Bg0 | Role::Bg1 | Role::Panel | Role::Panel2 | Role::Raise => Need::Surface,
        Role::Border | Role::Focus | Role::Accent | Role::Ghost | Role::Cursor => Need::NonText,
        Role::Text
        | Role::Dim
        | Role::Faint
        | Role::Red
        | Role::Green
        | Role::Amber
        | Role::Blue
        | Role::Teal
        | Role::Magenta
        | Role::Purple => Need::Text,
    }
}

/// The surfaces text and marks are drawn on: the ones the high-contrast
/// variant measures against.
pub fn surfaces(theme: &Theme) -> [Rgba; 4] {
    [theme.bg0, theme.bg1, theme.panel, theme.panel2]
}

/// How legible one role is in a draft.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Readout {
    /// The contrast ratio, 1 to 21.
    pub ratio: f32,
    /// The AA minimum for this role.
    pub min: f32,
    /// What it was measured against.
    pub on: &'static str,
}

impl Readout {
    /// Whether it reaches AA.
    pub fn pass(&self) -> bool {
        self.ratio + 0.005 >= self.min
    }

    /// `7.2:1`.
    pub fn ratio_label(&self) -> String {
        format!("{:.1}:1", self.ratio)
    }

    /// `7.2:1 AA ✓` or `2.9:1 AA 4.5 ✗`.
    pub fn label(&self) -> String {
        if self.pass() {
            format!("{} AA \u{2713}", self.ratio_label())
        } else {
            format!("{} AA {:.1} \u{2717}", self.ratio_label(), self.min)
        }
    }

    /// The sentence the selected role's status line and the accessibility tree
    /// use.
    pub fn sentence(&self, role: Role) -> String {
        let verdict = if self.pass() { "passes" } else { "is below" };
        match need(role) {
            Need::Surface => format!(
                "Text on {} is {}, which {verdict} AA ({:.1})",
                role.label(),
                self.ratio_label(),
                self.min
            ),
            _ => format!(
                "{} on {} is {}, which {verdict} AA ({:.1})",
                role.label(),
                self.on,
                self.ratio_label(),
                self.min
            ),
        }
    }
}

/// How legible `role` is in `theme`: text and marks against the worst of the
/// four surfaces, a surface by the primary text on it.
pub fn readout(theme: &Theme, role: Role) -> Readout {
    let color = role.get(theme);
    match need(role) {
        Need::Text => Readout {
            ratio: worst_contrast(color, &surfaces(theme)),
            min: AA_TEXT,
            on: "the surfaces",
        },
        Need::NonText => Readout {
            ratio: worst_contrast(color, &surfaces(theme)),
            min: AA_NON_TEXT,
            on: "the surfaces",
        },
        Need::Surface => Readout {
            ratio: contrast(theme.text, color),
            min: AA_TEXT,
            on: "text",
        },
    }
}

/// The roles below their AA minimum.
pub fn failing(theme: &Theme) -> Vec<Role> {
    Role::ALL
        .into_iter()
        .filter(|role| !readout(theme, *role).pass())
        .collect()
}

/// Which field has the keyboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Field {
    /// The selected role's hex value.
    Hex,
    /// The name to save under.
    Name,
}

/// One editing session.
#[derive(Clone, Debug)]
pub struct Builder {
    /// The preset the draft started from; Reset and the base picker use it.
    pub base: String,
    /// The theme in force when the builder opened: what Esc puts back.
    pub original: Theme,
    /// The theme being edited (shown on the whole app while it is edited).
    pub draft: Theme,
    /// The selected role, an index into [`Role::ALL`].
    pub selected: usize,
    /// The first role row shown.
    pub top: usize,
    /// The selected role's hex value, as typed.
    pub hex: TextInput,
    /// The name to save under, as typed.
    pub name: TextInput,
    /// Which field has the keyboard.
    pub focus: Field,
    /// Something to tell the user (a refusal, or what was saved).
    pub notice: Option<Notice>,
}

/// A line under the controls.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Notice {
    /// What it says.
    pub text: String,
    /// Whether it is a problem (drawn as one) rather than a note.
    pub problem: bool,
}

impl Builder {
    /// Start from `draft` (the theme without any high-contrast derivation),
    /// remembering `original` as what to restore. `base` is the preset it came
    /// from; `saved_as` is the name of the custom theme being edited, if it is
    /// one (so Save overwrites it).
    pub fn open(original: Theme, draft: Theme, base: &str, saved_as: Option<&str>) -> Self {
        let mut builder = Self {
            base: base.to_string(),
            original,
            draft,
            selected: 0,
            top: 0,
            hex: TextInput::new(),
            name: TextInput::with_text(saved_as.unwrap_or_default()),
            focus: Field::Hex,
            notice: None,
        };
        builder.load_hex();
        builder
    }

    /// The selected role.
    pub fn role(&self) -> Role {
        Role::ALL[self.selected.min(Role::ALL.len() - 1)]
    }

    /// The draft's colour for the selected role.
    pub fn color(&self) -> Rgba {
        self.role().get(&self.draft)
    }

    fn load_hex(&mut self) {
        let text = hex(self.color());
        self.hex.set_text(&text);
        self.hex.apply(Edit::SelectAll);
    }

    /// Select role `i`, loading its colour into the hex field.
    pub fn select(&mut self, i: usize) {
        self.selected = i.min(Role::ALL.len() - 1);
        self.notice = None;
        self.load_hex();
    }

    /// Move the selection by `delta` rows (clamped), keeping it in view of a
    /// list `visible` rows tall.
    pub fn move_by(&mut self, delta: isize, visible: usize) {
        let next = (self.selected as isize + delta).clamp(0, Role::ALL.len() as isize - 1) as usize;
        self.select(next);
        self.reveal(visible);
    }

    /// Scroll the list so the selected row is shown.
    pub fn reveal(&mut self, visible: usize) {
        let visible = visible.max(1);
        if self.selected < self.top {
            self.top = self.selected;
        } else if self.selected >= self.top + visible {
            self.top = self.selected + 1 - visible;
        }
        self.top = self.top.min(Role::ALL.len().saturating_sub(visible));
    }

    /// Apply an edit to the field that has the keyboard. A hex field that holds
    /// a valid colour puts it in the draft at once, so the app shows it as it
    /// is typed; one that does not leaves the draft alone and says why. Returns
    /// whether the draft changed.
    pub fn edit(&mut self, edit: Edit) -> bool {
        match self.focus {
            Field::Name => {
                self.name.apply(edit);
                self.notice = None;
                false
            }
            Field::Hex => {
                self.hex.apply(edit);
                self.sync_hex()
            }
        }
    }

    /// Read the hex field into the draft. `true` when the draft changed.
    pub fn sync_hex(&mut self) -> bool {
        match parse_hex(self.hex.text()) {
            Some(color) => {
                self.notice = None;
                if color == self.color() {
                    return false;
                }
                let role = self.role();
                self.draft.set_role(role, color);
                true
            }
            None => {
                self.notice = Some(Notice {
                    text: hex_problem(self.hex.text()),
                    problem: true,
                });
                false
            }
        }
    }

    /// Whether the hex field holds a colour.
    pub fn hex_valid(&self) -> bool {
        parse_hex(self.hex.text()).is_some()
    }

    /// Make the selected colour lighter (`delta > 0`) or darker, every channel
    /// by `delta`, clamped. The hex field follows. Returns whether it changed.
    pub fn nudge(&mut self, delta: i16) -> bool {
        let color = self.color();
        let channel = |v: f32| ((v * 255.0).round() as i16 + delta).clamp(0, 255) as u8;
        let next = Rgba::rgb8(
            channel(color.0[0]),
            channel(color.0[1]),
            channel(color.0[2]),
        );
        if next == color {
            return false;
        }
        let role = self.role();
        self.draft.set_role(role, next);
        self.notice = None;
        self.load_hex();
        true
    }

    /// Start over from the preset `name` (every edit is lost). `false` for a
    /// name that is not a preset.
    pub fn choose_base(&mut self, name: &str) -> bool {
        let Some(theme) = Theme::preset(name) else {
            return false;
        };
        self.base = name.to_string();
        self.draft = theme;
        self.draft.name = self.original.name.clone();
        self.notice = None;
        self.load_hex();
        true
    }

    /// The preset `step` places along the list from the base (wrapping).
    pub fn step_base(&mut self, step: isize) -> bool {
        let at = PRESETS.iter().position(|p| *p == self.base).unwrap_or(0) as isize;
        let next = (at + step).rem_euclid(PRESETS.len() as isize) as usize;
        self.choose_base(PRESETS[next])
    }

    /// Back to the base preset.
    pub fn reset(&mut self) {
        let base = self.base.clone();
        self.choose_base(&base);
    }

    /// Whether the draft differs from what was in force when the builder opened.
    pub fn dirty(&self) -> bool {
        Role::ALL
            .into_iter()
            .any(|role| role.get(&self.draft) != role.get(&self.original))
    }

    /// The name that would be saved: trimmed and lower-cased.
    pub fn save_name(&self) -> String {
        self.name.text().trim().to_lowercase()
    }

    /// Why the name cannot be saved, if it cannot.
    pub fn name_problem(&self) -> Option<String> {
        custom_name_problem(&self.save_name())
    }

    /// What Save would store: every role's colour, over the base preset.
    pub fn custom(&self) -> Option<CustomTheme> {
        if self.name_problem().is_some() {
            return None;
        }
        Some(CustomTheme {
            name: self.save_name(),
            base: self.base.clone(),
            colors: Role::ALL
                .into_iter()
                .map(|role| (role, role.get(&self.draft)))
                .collect(),
        })
    }

    /// The legibility of the selected role.
    pub fn readout(&self) -> Readout {
        readout(&self.draft, self.role())
    }

    /// Hash everything the box shows.
    pub fn hash_into(&self, h: &mut InputHasher) {
        h.put(&self.base)
            .put(&self.selected)
            .put(&self.top)
            .put(&self.hex.text())
            .put(&self.hex.caret())
            .put(&self.hex.selection())
            .put(&self.name.text())
            .put(&self.name.caret())
            .put(&self.name.selection())
            .put(&self.focus)
            .put(&self.notice);
        for role in Role::ALL {
            let c = role.get(&self.draft);
            h.put(&[c.0[0].to_bits(), c.0[1].to_bits(), c.0[2].to_bits()]);
        }
    }
}

/// What is wrong with hex text that does not parse.
pub fn hex_problem(text: &str) -> String {
    let digits = text.trim().strip_prefix('#').unwrap_or(text.trim());
    if let Some(bad) = digits.chars().find(|c| !c.is_ascii_hexdigit()) {
        format!("`{bad}` is not a hex digit; a colour is #rrggbb")
    } else {
        format!("{} hex digits; a colour is #rrggbb (six)", digits.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn builder() -> Builder {
        let theme = Theme::preset("prism").unwrap();
        Builder::open(theme.clone(), theme, "prism", None)
    }

    fn type_hex(b: &mut Builder, text: &str) -> bool {
        b.hex.apply(Edit::SelectAll);
        b.edit(Edit::Insert(text.into()))
    }

    #[test]
    fn it_opens_on_the_first_role_with_its_colour_in_the_field() {
        let b = builder();
        assert_eq!((b.role(), b.selected, b.focus), (Role::Bg0, 0, Field::Hex));
        assert_eq!(b.hex.text(), hex(b.draft.bg0));
        assert!(!b.dirty());
        assert_eq!(b.name.text(), "");
    }

    #[test]
    fn a_valid_hex_edits_the_draft_as_it_is_typed_and_an_invalid_one_does_not() {
        let mut b = builder();
        let before = b.draft.bg0;
        assert!(type_hex(&mut b, "#102030"));
        assert_eq!(b.draft.bg0, Rgba::rgb8(0x10, 0x20, 0x30));
        assert_eq!(
            b.draft.term_bg, b.draft.bg0,
            "what the theme derives from it follows"
        );
        assert!(b.dirty() && b.notice.is_none());
        // A half-typed colour leaves the draft where it was and says why.
        assert!(!type_hex(&mut b, "#1020"));
        assert_eq!(b.draft.bg0, Rgba::rgb8(0x10, 0x20, 0x30));
        let n = b.notice.clone().unwrap();
        assert!(n.problem && n.text.contains("4 hex digits"), "{n:?}");
        assert!(!b.hex_valid());
        let n = {
            type_hex(&mut b, "#10zz30");
            b.notice.clone().unwrap()
        };
        assert!(n.text.contains("`z` is not a hex digit"), "{n:?}");
        // Typing it back to a valid value clears the problem.
        assert!(type_hex(&mut b, "#abcdef"));
        assert!(b.notice.is_none() && b.hex_valid());
        assert_ne!(b.draft.bg0, before);
        // The `#` is optional; the same colour again changes nothing.
        assert!(!type_hex(&mut b, "ABCDEF"));
    }

    #[test]
    fn selecting_another_role_loads_its_colour_and_clears_a_problem() {
        let mut b = builder();
        type_hex(&mut b, "#12");
        assert!(b.notice.is_some());
        b.select(8);
        assert_eq!(b.role(), Role::Text);
        assert_eq!(b.hex.text(), hex(b.draft.text));
        assert!(b.notice.is_none());
        b.select(999);
        assert_eq!(b.role(), Role::Cursor, "clamped to the last role");
    }

    #[test]
    fn moving_keeps_the_selection_in_view_and_inside_the_list() {
        let mut b = builder();
        b.move_by(1, 5);
        assert_eq!((b.selected, b.top), (1, 0));
        b.move_by(10, 5);
        assert_eq!((b.selected, b.top), (11, 7));
        b.move_by(-3, 5);
        assert_eq!((b.selected, b.top), (8, 7));
        b.move_by(-8, 5);
        assert_eq!((b.selected, b.top), (0, 0));
        b.move_by(-1, 5);
        assert_eq!(b.selected, 0);
        b.move_by(1_000, 5);
        assert_eq!((b.selected, b.top), (19, 15));
        b.reveal(0);
        assert_eq!(b.top, 19, "a zero-row viewport still keeps the row first");
    }

    #[test]
    fn nudging_lightens_and_darkens_every_channel_and_stops_at_the_ends() {
        let mut b = builder();
        let before = b.draft.bg0;
        assert!(b.nudge(NUDGE));
        let c = b.draft.bg0;
        for i in 0..3 {
            assert!(c.0[i] > before.0[i], "channel {i}");
        }
        assert_eq!(b.hex.text(), hex(c), "the field follows");
        assert!(b.nudge(-NUDGE));
        assert_eq!(b.draft.bg0, before, "darker undoes lighter");
        b.select(8);
        b.draft.set_role(Role::Text, Rgba::rgb8(255, 255, 255));
        b.load_hex();
        assert!(!b.nudge(NUDGE), "white cannot go lighter");
        b.draft.set_role(Role::Text, Rgba::rgb8(0, 1, 0));
        assert!(b.nudge(-NUDGE_BIG));
        assert_eq!(b.draft.text, Rgba::rgb8(0, 0, 0), "clamped at black");
    }

    #[test]
    fn the_base_picker_starts_over_and_reset_returns_to_the_base() {
        let mut b = builder();
        type_hex(&mut b, "#010101");
        assert!(b.dirty());
        assert!(b.choose_base("nord"));
        assert_eq!(b.draft.bg0, Theme::preset("nord").unwrap().bg0);
        assert_eq!(b.base, "nord");
        assert_eq!(
            b.draft.name, b.original.name,
            "the draft keeps the name of what is in force"
        );
        assert!(!b.choose_base("no-such") && b.base == "nord");
        type_hex(&mut b, "#020202");
        b.reset();
        assert_eq!(b.draft.bg0, Theme::preset("nord").unwrap().bg0);
        assert_eq!(b.hex.text(), hex(b.draft.bg0));
        // Stepping wraps both ways.
        let n = PRESETS.len() as isize;
        let at = PRESETS.iter().position(|p| *p == "nord").unwrap() as isize;
        b.step_base(1);
        assert_eq!(b.base, PRESETS[((at + 1).rem_euclid(n)) as usize]);
        b.base = PRESETS[0].to_string();
        b.step_base(-1);
        assert_eq!(b.base, PRESETS[PRESETS.len() - 1]);
        b.step_base(1);
        assert_eq!(b.base, PRESETS[0]);
    }

    #[test]
    fn a_saved_theme_holds_every_role_over_its_base_under_a_clean_name() {
        let mut b = builder();
        assert!(b.custom().is_none(), "no name yet");
        assert_eq!(b.name_problem().as_deref(), Some("Give the theme a name"));
        b.focus = Field::Name;
        b.edit(Edit::Insert("  Dusk-2 ".into()));
        assert_eq!(b.save_name(), "dusk-2");
        b.focus = Field::Hex;
        type_hex(&mut b, "#102030");
        let saved = b.custom().unwrap();
        assert_eq!(
            (saved.name.as_str(), saved.base.as_str()),
            ("dusk-2", "prism")
        );
        assert_eq!(saved.colors.len(), Role::ALL.len());
        assert_eq!(saved.colors[0], (Role::Bg0, Rgba::rgb8(0x10, 0x20, 0x30)));
        // What was saved rebuilds the draft exactly.
        let rebuilt = Theme::custom(&saved).unwrap();
        for role in Role::ALL {
            assert_eq!(role.get(&rebuilt), role.get(&b.draft), "{role:?}");
        }
        b.focus = Field::Name;
        b.name.apply(Edit::SelectAll);
        b.edit(Edit::Insert("prism".into()));
        assert!(b.name_problem().unwrap().contains("built-in") && b.custom().is_none());
        b.name.apply(Edit::SelectAll);
        b.edit(Edit::Insert("Bad Name!".into()));
        assert!(b.name_problem().is_some());
    }

    #[test]
    fn editing_a_saved_theme_starts_with_its_name_so_save_overwrites_it() {
        let theme = Theme::preset("nord").unwrap();
        let b = Builder::open(theme.clone(), theme, "nord", Some("dusk"));
        assert_eq!(b.save_name(), "dusk");
        assert!(b.name_problem().is_none());
    }

    #[test]
    fn contrast_is_judged_against_the_surfaces_by_what_each_role_is() {
        let mut theme = Theme::preset("prism").unwrap();
        let white = Rgba::rgb8(255, 255, 255);
        let black = Rgba::rgb8(0, 0, 0);
        for role in [Role::Bg0, Role::Bg1, Role::Panel, Role::Panel2] {
            theme.set_role(role, black);
        }
        theme.set_role(Role::Text, white);
        theme.set_role(Role::Border, white);
        let text = readout(&theme, Role::Text);
        assert!((text.ratio - 21.0).abs() < 0.01 && text.pass() && text.min == AA_TEXT);
        assert_eq!(text.label(), "21.0:1 AA \u{2713}");
        // A mark has the lower non-text bar; a hue the text bar.
        assert_eq!(readout(&theme, Role::Border).min, AA_NON_TEXT);
        theme.set_role(Role::Red, Rgba::rgb8(60, 60, 60));
        let red = readout(&theme, Role::Red);
        assert!(!red.pass() && red.min == AA_TEXT, "{red:?}");
        assert!(red.label().contains("AA 4.5") && red.label().contains('\u{2717}'));
        // A surface is judged by the text on it: white text on black, then on grey.
        assert!((readout(&theme, Role::Bg1).ratio - 21.0).abs() < 0.01);
        theme.set_role(Role::Raise, Rgba::rgb8(200, 200, 200));
        let raise = readout(&theme, Role::Raise);
        assert!(!raise.pass() && raise.on == "text", "{raise:?}");
        // The worst surface counts: one light panel drags a light role down.
        let mut t = theme.clone();
        t.set_role(Role::Panel2, white);
        assert!(readout(&t, Role::Text).ratio < 1.1);
        assert!(failing(&t).contains(&Role::Text));
        assert!(!failing(&theme).contains(&Role::Text));
        let sentence = text.sentence(Role::Text);
        assert!(
            sentence.contains("Text on the surfaces is 21.0:1")
                && sentence.contains("passes AA (4.5)"),
            "{sentence}"
        );
        assert!(raise.sentence(Role::Raise).starts_with("Text on Raised is"));
    }

    #[test]
    fn the_hash_sees_every_visible_change() {
        let mut a = builder();
        let h = |b: &Builder| {
            let mut x = InputHasher::new();
            b.hash_into(&mut x);
            x.finish()
        };
        let base = h(&a);
        assert_eq!(base, h(&builder()), "deterministic");
        a.nudge(NUDGE);
        let nudged = h(&a);
        assert_ne!(base, nudged);
        a.focus = Field::Name;
        assert_ne!(nudged, h(&a));
    }
}
