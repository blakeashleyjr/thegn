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
    /// Select a theme by its built-in name, local name, or local ID.
    Set {
        /// Built-in preset, local theme name, or local theme ID.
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
    /// Rename a local theme's display name while preserving its ID.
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
            print_preview(&format!("{} ({})", user.meta.name, user.id()), &pal);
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
    let dir = util::thegn_config_dir().join("themes");
    let (users, warnings, conflicts) =
        crate::theme_store::scan_dir_with_conflicts(&dir, Some(name));
    for warning in &warnings {
        msg::warn(warning);
    }
    let selection = if thegn_core::theme_identity::is_builtin(name) {
        name.to_owned()
    } else {
        let selection =
            selection_from_catalog(name, &users, &conflicts).map_err(anyhow::Error::msg)?;
        let (id_users, _, id_conflicts) =
            crate::theme_store::scan_dir_with_conflicts(&dir, Some(&selection));
        selection_from_catalog(&selection, &id_users, &id_conflicts).map_err(anyhow::Error::msg)?
    };
    write_selection(config_path, &selection)?;
    msg::info(&format!(
        "theme set to `{name}` in {}",
        config_path.display()
    ));
    Ok(())
}

fn selection_from_catalog(
    name: &str,
    users: &[UserTheme],
    conflicts: &crate::theme_store::ThemeScanConflicts,
) -> Result<String, String> {
    let ambiguous_in_scan = if let Some(id) = thegn_core::theme_identity::ThemeId::parse(name) {
        conflicts.ids.contains(id.as_str())
    } else {
        let identity = thegn_core::theme_identity::identity(name);
        let filename = format!("{identity}.toml");
        conflicts.identities.contains(&identity) || conflicts.id_files.contains(&filename)
    };
    if ambiguous_in_scan {
        return Err(format!(
            "theme selection `{name}` is ambiguous; choose a listed theme ID"
        ));
    }
    match thegn_core::theme_identity::ThemeCatalog::new(users).resolve_user(name) {
        Ok(Some(theme)) => Ok(theme.id().to_string()),
        Ok(None) => Err(format!("unknown theme `{name}`; run `thegn theme list`")),
        Err(_) => Err(format!(
            "theme selection `{name}` is ambiguous; choose a listed theme ID"
        )),
    }
}

fn import(path: &Path, name: Option<&str>) -> Result<()> {
    let bytes = crate::theme_store::read_bounded(path).map_err(anyhow::Error::msg)?;
    let mut theme = thegn_core::theme_import::import_gogh(&bytes)?;
    if let Some(name) = name {
        theme.meta.name = name.to_owned();
        theme.meta.id = Some(thegn_core::theme_identity::ThemeId::new());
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

#[cfg(test)]
mod tests {
    use super::selection_from_catalog;
    use thegn_core::theme_user::UserTheme;

    #[test]
    fn cli_selection_reports_a_quarantined_duplicate_id() {
        let dir = tempfile::tempdir().unwrap();
        let palette = thegn_core::theme::Palette::default();
        let first = UserTheme::from_palette("First", &palette);
        let mut second = UserTheme::from_palette("Second", &palette);
        second.meta.id = first.meta.id.clone();
        std::fs::write(dir.path().join("first.toml"), first.to_toml().unwrap()).unwrap();
        std::fs::write(dir.path().join("second.toml"), second.to_toml().unwrap()).unwrap();

        let (users, warnings, conflicts) =
            crate::theme_store::scan_dir_with_conflicts(dir.path(), None);
        assert!(users.is_empty());
        assert!(
            warnings
                .iter()
                .any(|warning| warning.starts_with("ambiguous user theme ID")),
            "expected the duplicate ID to be reported: {warnings:?}"
        );
        let id = first.id().to_string();
        let error = selection_from_catalog(&id, &users, &conflicts).unwrap_err();
        assert!(error.contains("ambiguous"));
    }

    #[test]
    fn cli_selection_ignores_an_unrelated_ambiguous_id_warning() {
        for dir_name in ["user.toml-cache", "user.toml"] {
            let dir = tempfile::tempdir().unwrap();
            let themes = dir.path().join(dir_name);
            std::fs::create_dir_all(&themes).unwrap();
            let palette = thegn_core::theme::Palette::default();
            let user = UserTheme::from_palette("user", &palette);
            let first = UserTheme::from_palette("First", &palette);
            let mut second = UserTheme::from_palette("Second", &palette);
            second.meta.id = first.meta.id.clone();
            std::fs::write(themes.join("user.toml"), user.to_toml().unwrap()).unwrap();
            std::fs::write(themes.join("first.toml"), first.to_toml().unwrap()).unwrap();
            std::fs::write(themes.join("second.toml"), second.to_toml().unwrap()).unwrap();

            let (users, warnings, conflicts) =
                crate::theme_store::scan_dir_with_conflicts(&themes, Some("user"));
            assert_eq!(users.len(), 1, "{dir_name}");
            assert!(
                warnings
                    .iter()
                    .any(|warning| warning.starts_with("ambiguous user theme ID")),
                "{dir_name}: expected the duplicate ID to be reported: {warnings:?}"
            );
            assert_eq!(
                selection_from_catalog("user", &users, &conflicts).unwrap(),
                user.id().to_string(),
                "{dir_name}"
            );
            let id = first.id().to_string();
            assert!(
                selection_from_catalog(&id, &users, &conflicts)
                    .unwrap_err()
                    .contains("ambiguous"),
                "{dir_name}: selecting the duplicated ID itself must be refused"
            );
        }
    }
}
