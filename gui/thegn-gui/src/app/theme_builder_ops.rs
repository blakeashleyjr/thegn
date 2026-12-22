//! The theme builder overlay: opening it over the running theme, keys, clicks,
//! the live preview and Save.
//!
//! While the builder is open the app's own theme **is** the draft, so every
//! surface, the panes and the builder itself are drawn in the colours being
//! edited. The theme that was in force when it opened is kept in the builder;
//! closing the overlay (Esc, or the chord again) puts it back unless the theme
//! was saved, and Save re-seats it as the saved theme so closing keeps it.
//! A saved theme lives in the GUI config (`[theme.NAME]`) and is chosen like a
//! preset, in Settings or the palette.

use thegn_term::input::{Key, Mods};

use super::{App, Effect, KeyInput};
use crate::surfaces::Overlay;
use crate::surfaces::settings::Change;
use crate::surfaces::theme_builder::{Builder, Field, NUDGE, NUDGE_BIG, Notice};
use crate::surfaces::toast::Level;
use crate::theme::Theme;
use crate::ui::text_input::Edit;

/// Hit codes the builder's controls register (`SurfaceHit::Action`).
pub mod code {
    /// The name field.
    pub const NAME: u8 = 20;
    /// Save.
    pub const SAVE: u8 = 21;
    /// Reset to the base preset.
    pub const RESET: u8 = 22;
    /// The previous base preset.
    pub const BASE_PREV: u8 = 23;
    /// The next base preset.
    pub const BASE_NEXT: u8 = 24;
    /// Darker.
    pub const DARKER: u8 = 25;
    /// Lighter.
    pub const LIGHTER: u8 = 26;
}

impl App {
    /// A builder over the theme in force.
    pub(super) fn new_theme_builder(&self) -> Builder {
        let name = self.theme.name.clone();
        let custom = self.surfaces.prefs.themes.iter().find(|t| t.name == name);
        let base = match custom {
            Some(custom) => custom.base.clone(),
            None if thegn_proto::theme::PRESETS.contains(&name.as_str()) => name.clone(),
            None => "prism".to_string(),
        };
        // The draft is the theme without the high-contrast derivation, so a
        // saved theme never bakes it in; the preview puts it back on.
        let draft = self
            .resolve_theme(&name)
            .unwrap_or_else(|| self.theme.clone());
        Builder::open(
            self.theme.clone(),
            draft,
            &base,
            custom.map(|t| t.name.as_str()),
        )
    }

    /// Show the draft on the whole app.
    fn builder_preview(&mut self) {
        let Some(Overlay::ThemeBuilder(b)) = &self.surfaces.overlay else {
            return;
        };
        let draft = b.draft.clone();
        self.theme = if self.surfaces.prefs.high_contrast {
            draft.high_contrast()
        } else {
            draft
        };
        self.geometry();
    }

    /// Put back the theme that was in force when the builder opened.
    pub(super) fn builder_restore(&mut self, builder: &Builder) {
        self.theme = builder.original.clone();
        self.geometry();
    }

    fn builder_rows_visible(&self) -> usize {
        self.surface_geom().map_or(1, |g| {
            let (_, _, list) = crate::surfaces::geom::builder_areas(g.body, self.scale);
            crate::surfaces::geom::capacity(list, crate::surfaces::geom::BUILDER_ROW_H * self.scale)
                .max(1)
        })
    }

    /// Save the draft under the name in the name field.
    pub(super) fn builder_save(&mut self, fx: &mut Vec<Effect>) {
        let Some(Overlay::ThemeBuilder(b)) = &mut self.surfaces.overlay else {
            return;
        };
        let Some(custom) = b.custom() else {
            b.focus = Field::Name;
            b.notice = b.name_problem().map(|text| Notice {
                text,
                problem: true,
            });
            self.input_chrome();
            return;
        };
        let replaced = self
            .surfaces
            .prefs
            .themes
            .iter()
            .any(|t| t.name == custom.name);
        let name = custom.name.clone();
        self.surfaces.prefs.themes.retain(|t| t.name != name);
        self.surfaces.prefs.themes.push(custom.clone());
        // Selecting it applies it, remembers the choice and writes the config.
        self.apply_change(Change::Theme(name.clone()), fx);
        if let (Some(Overlay::ThemeBuilder(b)), Some(saved)) =
            (&mut self.surfaces.overlay, Theme::custom(&custom))
        {
            // What Esc restores is now the saved theme.
            b.original = self.theme.clone();
            b.draft = saved;
            b.notice = Some(Notice {
                text: if replaced {
                    format!("Saved over `{name}` and selected it")
                } else {
                    format!("Saved as `{name}` and selected it")
                },
                problem: false,
            });
        }
        self.notify(Level::Success, &format!("Theme `{name}` saved"));
    }

    /// A key while the builder is open. `true` when it was.
    pub(super) fn theme_builder_key(&mut self, k: &KeyInput, fx: &mut Vec<Effect>) -> bool {
        if !matches!(self.surfaces.overlay, Some(Overlay::ThemeBuilder(_))) {
            return false;
        }
        // The chord that opens a surface toggles it: it is not the builder's key.
        if let Some(key) = k.key
            && crate::surfaces::keys::toggle_action(self.bindings(), key, k.mods).is_some()
        {
            return false;
        }
        let visible = self.builder_rows_visible();
        let (ctrl, alt, shift) = (
            k.mods.contains(Mods::CTRL),
            k.mods.contains(Mods::ALT),
            k.mods.contains(Mods::SHIFT),
        );
        let ch = match k.key {
            Some(Key::Char(c)) => Some(c.to_ascii_lowercase()),
            _ => None,
        };
        // Chords that work from either field.
        if ctrl && !alt && !shift && ch == Some('s') {
            self.builder_save(fx);
            return true;
        }
        if ctrl && !alt && !shift && ch == Some('r') {
            self.builder_reset();
            return true;
        }
        if alt && !ctrl {
            let nudge = if shift { NUDGE_BIG } else { NUDGE };
            match k.key {
                Some(Key::Up) => return self.builder_nudge(nudge),
                Some(Key::Down) => return self.builder_nudge(-nudge),
                Some(Key::Left) => return self.builder_base(-1),
                Some(Key::Right) => return self.builder_base(1),
                _ => {}
            }
        }
        use crate::surfaces::keys::OKey;
        let Some(ok) = crate::surfaces::keys::okey(k) else {
            return true;
        };
        let mut close = false;
        let mut save = false;
        let mut preview = false;
        if let Some(Overlay::ThemeBuilder(b)) = &mut self.surfaces.overlay {
            match ok {
                OKey::Close => close = true,
                OKey::Tab | OKey::BackTab => {
                    b.focus = if b.focus == Field::Hex {
                        Field::Name
                    } else {
                        Field::Hex
                    };
                }
                OKey::Enter if b.focus == Field::Name => save = true,
                OKey::Enter => {
                    // A valid value is already in the draft; Enter moves on.
                    if b.hex_valid() {
                        b.move_by(1, visible);
                    }
                }
                OKey::Up if b.focus == Field::Hex => b.move_by(-1, visible),
                OKey::Down if b.focus == Field::Hex => b.move_by(1, visible),
                OKey::PageUp if b.focus == Field::Hex => b.move_by(-(visible as isize), visible),
                OKey::PageDown if b.focus == Field::Hex => b.move_by(visible as isize, visible),
                OKey::Top if b.focus == Field::Hex => b.move_by(isize::MIN / 2, visible),
                OKey::Bottom if b.focus == Field::Hex => b.move_by(isize::MAX / 2, visible),
                OKey::Paste => fx.push(Effect::ReadClipboard),
                OKey::Space => preview = b.edit(Edit::Insert(" ".into())),
                OKey::Edit(edit) => preview = b.edit(edit),
                _ => {}
            }
        }
        if close {
            self.close_overlay();
        }
        if save {
            self.builder_save(fx);
        }
        if preview {
            self.builder_preview();
        }
        self.input_chrome();
        true
    }

    /// Clipboard or IME text for the field that has the keyboard.
    pub(super) fn theme_builder_text(&mut self, text: &str) -> bool {
        let Some(Overlay::ThemeBuilder(b)) = &mut self.surfaces.overlay else {
            return false;
        };
        let changed = b.edit(Edit::Insert(text.to_owned()));
        if changed {
            self.builder_preview();
        }
        self.input_chrome();
        true
    }

    fn builder_nudge(&mut self, delta: i16) -> bool {
        let changed = match &mut self.surfaces.overlay {
            Some(Overlay::ThemeBuilder(b)) => b.nudge(delta),
            _ => false,
        };
        if changed {
            self.builder_preview();
        }
        self.input_chrome();
        true
    }

    fn builder_base(&mut self, step: isize) -> bool {
        let changed = match &mut self.surfaces.overlay {
            Some(Overlay::ThemeBuilder(b)) => b.step_base(step),
            _ => false,
        };
        if changed {
            self.builder_preview();
        }
        self.input_chrome();
        true
    }

    fn builder_reset(&mut self) {
        if let Some(Overlay::ThemeBuilder(b)) = &mut self.surfaces.overlay {
            b.reset();
            b.notice = Some(Notice {
                text: format!("Back to {}", b.base),
                problem: false,
            });
        }
        self.builder_preview();
        self.input_chrome();
    }

    /// A click or press on one of the builder's hits.
    pub(super) fn theme_builder_click(
        &mut self,
        hit: crate::surfaces::SurfaceHit,
        fx: &mut Vec<Effect>,
    ) {
        use crate::surfaces::SurfaceHit as H;
        let visible = self.builder_rows_visible();
        match hit {
            H::Row(i) => {
                if let Some(Overlay::ThemeBuilder(b)) = &mut self.surfaces.overlay {
                    b.select(usize::from(i));
                    b.focus = Field::Hex;
                    b.reveal(visible);
                }
            }
            H::Search => {
                if let Some(Overlay::ThemeBuilder(b)) = &mut self.surfaces.overlay {
                    b.focus = Field::Hex;
                }
            }
            H::Action(code::NAME) => {
                if let Some(Overlay::ThemeBuilder(b)) = &mut self.surfaces.overlay {
                    b.focus = Field::Name;
                }
            }
            H::Action(code::SAVE) => self.builder_save(fx),
            H::Action(code::RESET) => self.builder_reset(),
            H::Action(code::BASE_PREV) => {
                self.builder_base(-1);
            }
            H::Action(code::BASE_NEXT) => {
                self.builder_base(1);
            }
            H::Action(code::DARKER) => {
                self.builder_nudge(-NUDGE);
            }
            H::Action(code::LIGHTER) => {
                self.builder_nudge(NUDGE);
            }
            _ => {}
        }
        self.input_chrome();
    }

    /// The wheel over the role list.
    pub(super) fn theme_builder_wheel(&mut self, delta: isize) {
        let visible = self.builder_rows_visible();
        if let Some(Overlay::ThemeBuilder(b)) = &mut self.surfaces.overlay {
            let max = crate::theme::Role::ALL.len().saturating_sub(visible);
            b.top = (b.top as isize + delta).clamp(0, max as isize) as usize;
        }
    }

    /// The selected role's hex field is the surface's text field.
    pub fn builder_open(&self) -> bool {
        matches!(self.surfaces.overlay, Some(Overlay::ThemeBuilder(_)))
    }
}
