//! The register actions: `paste-register` and "copy selection to register".
//!
//! Both are a picker (the dialog's filtered list) over this client's registers
//! ([`crate::registers`]). Enter applies the highlighted entry; Escape and the
//! Cancel button leave everything as it was.

use super::dialog::{Dialog, PickValue, Purpose};
use super::{App, Effect, encode_paste};
use crate::registers::{self, CLIPBOARD};
use crate::surfaces::toast::Level;

impl App {
    /// `paste-register`: choose a register to paste into the focused pane.
    pub(super) fn open_paste_register(&mut self) {
        if self.terminal_visible_and_focused() {
            let items = registers::paste_items(&self.surfaces.prefs.registers);
            self.open_dialog(Dialog::paste_register(items));
        } else {
            self.notify(
                Level::Warn,
                "paste from register: focus a visible interactive pane first",
            );
        }
    }

    /// "Copy selection to register": choose where the selection is kept. The
    /// selection is taken now, so what is kept is what was highlighted when the
    /// picker opened.
    pub(super) fn open_yank_register(&mut self) {
        let Some(text) = self.selected_text() else {
            self.notify(
                Level::Warn,
                "copy to register: select some text in a pane first",
            );
            return;
        };
        if let Some(why) = registers::refusal(&text) {
            self.notify(Level::Warn, &format!("copy to register: {why}"));
            return;
        }
        let items = registers::yank_items(&self.surfaces.prefs.registers);
        self.open_dialog(Dialog::yank_register(items, text));
    }

    /// The register picker's primary button: do what its purpose says with the
    /// chosen entry. `false` when the dialog is not a register picker.
    pub(super) fn register_chosen(&mut self, d: &Dialog, fx: &mut Vec<Effect>) -> bool {
        let chosen = d
            .pick
            .as_ref()
            .and_then(|p| p.chosen())
            .map(|c| c.value.clone());
        match (&d.purpose, chosen) {
            (Purpose::PasteRegister, Some(PickValue::Register(name))) => {
                self.paste_register(name, fx);
                true
            }
            (Purpose::YankRegister { text }, Some(PickValue::Register(name))) => {
                self.yank_register(name, text, fx);
                true
            }
            (Purpose::PasteRegister | Purpose::YankRegister { .. }, _) => true,
            _ => false,
        }
    }

    pub(super) fn paste_register(&mut self, name: char, fx: &mut Vec<Effect>) {
        if !self.terminal_visible_and_focused() {
            self.notify(
                Level::Warn,
                "paste from register: focus a visible interactive pane first",
            );
            return;
        }
        if name == CLIPBOARD {
            // The ordinary paste: read the clipboard, answered by `UiEvent::Paste`.
            fx.push(Effect::ReadClipboard);
            return;
        }
        let Some(text) = self.surfaces.prefs.registers.get(&name).cloned() else {
            self.notify(Level::Warn, &format!("register {name} is empty"));
            return;
        };
        let Some(p) = self.focused() else { return };
        let bytes = encode_paste(&text, &Self::modes(p));
        self.send_paste_to_focused(bytes, fx);
    }

    pub(super) fn yank_register(&mut self, name: char, text: &str, fx: &mut Vec<Effect>) {
        match registers::yank(&mut self.surfaces.prefs.registers, name, text) {
            Ok(()) => {
                fx.push(Effect::PersistConfig {
                    cfg: Box::new(self.surfaces.prefs.clone()),
                    edited: None,
                });
                self.notify(
                    Level::Success,
                    &format!(
                        "copied {} characters to register {name}",
                        text.chars().count()
                    ),
                );
            }
            Err(why) => self.notify(Level::Warn, &format!("copy to register: {why}")),
        }
    }
}
