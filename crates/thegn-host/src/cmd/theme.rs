//! `thegn theme` — list, select, and import themes without launching the TUI.

use anyhow::Result;
use std::path::{Path, PathBuf};

use thegn_core::config::Config;
use thegn_core::theme::{self, PRESETS};
use thegn_core::theme_contrast::{self, Bar};
use thegn_core::theme_user::UserTheme;
use thegn_core::{msg, outln, util};

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// List all available built-in and valid local themes.
    List,
    /// Select a theme by its built-in or local name.
    Set {
        /// Built-in preset or local theme name.
        name: String,
    },
    /// Import a local Gogh YAML or JSON file as a user theme.
    Import {
        /// Local Gogh scheme path.
        file: PathBuf,
        /// Override the name in the Gogh document.
        #[arg(long)]
        name: Option<String>,
    },
    /// Rename a local theme (its storage identity is its name); the active theme cannot be renamed.
    Rename {
        /// Current local theme name.
        old: String,
        /// New theme name.
        new: String,
    },
}

pub fn run(cfg: &Config, action: Action, config_path: PathBuf) -> Result<()> {
    match action {
        Action::List => list(&cfg.theme.preset),
        Action::Set { name } => set(&name, &config_path),
        Action::Import { file, name } => import(&file, name.as_deref()),
        Action::Rename { old, new } => rename(&cfg.theme.preset, &old, &new),
    }
}

fn list(active: &str) -> Result<()> {
    let users = read_user_themes(Some(active));
    for name in PRESETS {
        if let Some(pal) = theme::preset(name) {
            print_preview(name, &pal);
        }
    }
    for user in users {
        // Built-ins are authoritative when a local file has the same name.
        if thegn_core::theme_identity::is_builtin(&user.meta.name) {
            continue;
        }
        if let Ok(pal) = user.palette() {
            print_preview(&user.meta.name, &pal);
        }
    }
    Ok(())
}

fn print_preview(name: &str, pal: &theme::Palette) {
    let bg = theme::bg(&pal.bg0);
    let text = theme::fg(&pal.text);
    let accent = theme::fg(&pal.accent);
    let reset = theme::RESET;
    outln!("{bg} {name:<22} {text} Text {accent} Accent {reset}");
}

fn set(name: &str, config_path: &Path) -> Result<()> {
    let known = thegn_core::theme_identity::is_builtin(name)
        || read_user_themes(Some(name))
            .iter()
            .any(|theme| thegn_core::theme_identity::matches(&theme.meta.name, name));
    if known {
        write_selection(config_path, name)?;
    } else {
        anyhow::bail!("unknown theme `{name}`; run `thegn theme list`");
    }
    msg::info(&format!(
        "theme set to `{name}` in {}",
        config_path.display()
    ));
    Ok(())
}

fn import(path: &Path, name: Option<&str>) -> Result<()> {
    let bytes = crate::theme_store::read_bounded(path).map_err(anyhow::Error::msg)?;
    let mut theme = thegn_core::theme_import::import_gogh(&bytes)?;
    if let Some(name) = name {
        theme.meta.name = name.to_owned();
    }
    theme.validate()?;
    let dir = util::thegn_config_dir().join("themes");
    crate::theme_store::write_theme(&dir, &theme).map_err(anyhow::Error::msg)?;
    report_contrast_warnings(&theme);
    msg::info(&format!("theme imported as `{}`", theme.meta.name));
    Ok(())
}

fn rename(active: &str, old: &str, new: &str) -> Result<()> {
    let dir = util::thegn_config_dir().join("themes");
    let outcome = crate::theme_rename::rename_theme(&dir, old, new, Some(active))
        .map_err(anyhow::Error::msg)?;
    msg::info(&format!(
        "theme `{}` renamed to `{}`",
        outcome.old_name, outcome.new_name
    ));
    match outcome.old_removal {
        crate::theme_rename::OldFileRemoval::Removed => {}
        crate::theme_rename::OldFileRemoval::Changed => msg::warn(&format!(
            "the old theme file for `{}` changed while renaming and was left in place; remove it yourself if it is no longer needed",
            outcome.old_name
        )),
        crate::theme_rename::OldFileRemoval::Failed(error) => msg::warn(&format!(
            "could not remove the old theme file for `{}` after renaming: {error}; remove it yourself if it is no longer needed",
            outcome.old_name
        )),
    }
    Ok(())
}

fn report_contrast_warnings(theme: &UserTheme) {
    let Ok(palette) = theme.palette() else {
        return;
    };
    for finding in theme_contrast::audit(&palette, Bar::Preset) {
        msg::warn(&format!(
            "contrast warning: {} on {} {:.2} < {:.1}",
            finding.fg, finding.bg, finding.ratio, finding.min
        ));
    }
}

fn read_user_themes(active: Option<&str>) -> Vec<UserTheme> {
    let dir = util::thegn_config_dir().join("themes");
    let (themes, warnings) = crate::theme_store::scan_dir(&dir, active);
    for warning in warnings {
        msg::warn(&warning);
    }
    themes
}

fn write_selection(path: &Path, preset: &str) -> Result<()> {
    crate::theme_store::write_theme_selection(path, preset, None).map_err(anyhow::Error::msg)
}
