use std::path::Path;

use sha2::{Digest, Sha256};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RenameOutcome {
    pub(crate) old_name: String,
    pub(crate) new_name: String,
    pub(crate) old_removal: OldFileRemoval,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum OldFileRemoval {
    Removed,
    Changed,
    Failed(String),
}

pub(crate) fn rename_theme(
    dir: &Path,
    old: &str,
    new: &str,
    active: Option<&str>,
) -> Result<RenameOutcome, String> {
    rename_theme_with_remover(dir, old, new, active, |path| std::fs::remove_file(path))
}

fn rename_theme_with_remover<F>(
    dir: &Path,
    old: &str,
    new: &str,
    active: Option<&str>,
    remove_file: F,
) -> Result<RenameOutcome, String>
where
    F: FnOnce(&Path) -> std::io::Result<()>,
{
    let old_slug = crate::theme_store::identity_slug(old);
    let new_slug = crate::theme_store::identity_slug(new);
    if thegn_core::theme::PRESETS
        .iter()
        .any(|preset| crate::theme_store::identity_slug(preset) == old_slug)
    {
        return Err(format!(
            "theme `{old}` is a built-in preset and cannot be renamed (nothing was written)"
        ));
    }

    // Pin the theme being renamed, not the active one: the scan reads only a
    // bounded set of files, and the active theme is refused below anyway, so
    // pinning `old` keeps a theme past the file cap renameable.
    let (themes, _warnings, hashes) = crate::theme_store::scan_dir_hashed(dir, Some(old));
    let Some(found) = themes
        .iter()
        .find(|theme| crate::theme_store::identity_slug(&theme.meta.name) == old_slug)
    else {
        return Err(format!(
            "unknown user theme `{old}`; run `thegn theme list` (nothing was written)"
        ));
    };

    let active_matches = active.is_some_and(|selection| {
        if let Some(id) = thegn_core::theme_identity::ThemeId::parse(selection) {
            found.id() == id
        } else {
            crate::theme_store::identity_slug(selection) == old_slug
        }
    });
    if active_matches {
        return Err(format!(
            "theme `{old}` is the active theme; select another with `thegn theme set <name>` first (nothing was written)"
        ));
    }
    if new_slug == old_slug {
        return Err(format!(
            "`{new}` has the same storage identity as `{old}`; nothing to rename (nothing was written)"
        ));
    }

    let mut renamed = found.clone();
    renamed.meta.id = Some(found.id());
    renamed.meta.name = new.to_owned();
    renamed.ensure_identity();
    crate::theme_store::write_theme(dir, &renamed).map_err(with_nothing_written_note)?;

    let expected = hashes.get(&old_slug).copied();
    let old_path = dir.join(format!("{old_slug}.toml"));
    let old_removal = expected.map_or(OldFileRemoval::Changed, |hash| {
        remove_if_unchanged(&old_path, hash, remove_file)
    });
    if old_removal != OldFileRemoval::Removed {
        tracing::debug!(
            target: "thegn::theme",
            path = %old_path.display(),
            ?old_removal,
            "old theme file was not removed after rename"
        );
    }

    Ok(RenameOutcome {
        old_name: found.meta.name.clone(),
        new_name: renamed.meta.name,
        old_removal,
    })
}

fn with_nothing_written_note(error: String) -> String {
    if error.contains("nothing was written") {
        error
    } else {
        format!("{error} (nothing was written)")
    }
}

fn remove_if_unchanged<F>(path: &Path, expected: [u8; 32], remove_file: F) -> OldFileRemoval
where
    F: FnOnce(&Path) -> std::io::Result<()>,
{
    let Ok(bytes) = crate::theme_store::read_bounded(path) else {
        return OldFileRemoval::Changed;
    };
    let actual: [u8; 32] = Sha256::digest(&bytes).into();
    if actual != expected {
        return OldFileRemoval::Changed;
    }
    match remove_file(path) {
        Ok(()) => OldFileRemoval::Removed,
        Err(error) => OldFileRemoval::Failed(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use sha2::{Digest, Sha256};
    use thegn_core::theme_user::UserTheme;

    use super::{
        OldFileRemoval, remove_if_unchanged, rename_theme, rename_theme_with_remover,
        with_nothing_written_note,
    };

    fn private_temp_dir() -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        thegn_core::fsperm::ensure_private_dir(temp.path()).unwrap();
        temp
    }

    fn theme(name: &str) -> UserTheme {
        UserTheme::from_palette(name, &thegn_core::config::Config::default().palette())
    }

    fn save(dir: &std::path::Path, name: &str) {
        crate::theme_store::write_theme(dir, &theme(name)).unwrap();
    }

    #[test]
    fn rename_moves_the_theme_to_the_new_slug() {
        let temp = private_temp_dir();
        let dir = temp.path();
        let original = theme("Old Name");
        crate::theme_store::write_theme(dir, &original).unwrap();

        let outcome = rename_theme(dir, "Old Name", "New Name", Some("prism")).unwrap();

        assert_eq!(outcome.old_removal, OldFileRemoval::Removed);
        assert_eq!(outcome.old_name, "Old Name");
        assert_eq!(outcome.new_name, "New Name");
        assert!(!dir.join("old-name.toml").exists());
        assert!(dir.join("new-name.toml").exists());
        let (themes, _) = crate::theme_store::scan_dir(dir, None);
        assert_eq!(themes.len(), 1);
        assert_eq!(themes[0].meta.name, "New Name");
        assert_eq!(themes[0].id(), original.id());
        assert_eq!(themes[0].palette().unwrap(), original.palette().unwrap());
    }

    #[test]
    fn rename_preserves_the_old_file_and_reports_removal_errors() {
        let temp = private_temp_dir();
        save(temp.path(), "Old Name");

        let outcome = rename_theme_with_remover(temp.path(), "Old Name", "New Name", None, |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "read-only themes directory",
            ))
        })
        .unwrap();

        assert_eq!(
            outcome.old_removal,
            OldFileRemoval::Failed("read-only themes directory".into())
        );
        assert!(temp.path().join("old-name.toml").exists());
        assert!(temp.path().join("new-name.toml").exists());
    }

    #[test]
    fn rename_upgrades_a_legacy_theme_and_preserves_its_migration_id() {
        let temp = private_temp_dir();
        let dir = temp.path();
        let original = theme("Legacy Theme");
        let legacy = original
            .to_toml()
            .unwrap()
            .replace("version = 2", "version = 1")
            .lines()
            .filter(|line| !line.starts_with("id = "))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(dir.join("legacy-theme.toml"), legacy).unwrap();
        let migration_id = thegn_core::theme_identity::ThemeId::for_name("Legacy Theme");

        let outcome = rename_theme(dir, "Legacy Theme", "Renamed Theme", Some("prism")).unwrap();

        assert_eq!(outcome.old_removal, OldFileRemoval::Removed);
        assert!(!dir.join("legacy-theme.toml").exists());
        let renamed =
            UserTheme::from_toml(&std::fs::read_to_string(dir.join("renamed-theme.toml")).unwrap())
                .unwrap();
        assert_eq!(renamed.version, thegn_core::theme_user::USER_THEME_VERSION);
        assert_eq!(renamed.id(), migration_id);
    }

    #[test]
    fn rename_allows_reusing_the_old_name_with_a_distinct_id() {
        let temp = private_temp_dir();
        let dir = temp.path();
        let original = theme("Before");
        crate::theme_store::write_theme(dir, &original).unwrap();
        rename_theme(dir, "Before", "After", Some("prism")).unwrap();

        let replacement = theme("Before");
        crate::theme_store::write_theme(dir, &replacement).unwrap();
        let (themes, _) = crate::theme_store::scan_dir(dir, None);
        let catalog = thegn_core::theme_identity::ThemeCatalog::new(&themes);

        assert_ne!(original.id(), replacement.id());
        assert_eq!(
            catalog
                .resolve_user(original.id().as_str())
                .unwrap()
                .unwrap()
                .meta
                .name,
            "After"
        );
        assert_eq!(
            catalog
                .resolve_user(replacement.id().as_str())
                .unwrap()
                .unwrap()
                .meta
                .name,
            "Before"
        );
    }

    #[test]
    fn rename_refuses_the_active_theme() {
        for active in ["Old Name", "old-name"] {
            let temp = private_temp_dir();
            let dir = temp.path();
            save(dir, "Old Name");
            let old_bytes = std::fs::read(dir.join("old-name.toml")).unwrap();

            let error = rename_theme(dir, "Old Name", "New Name", Some(active)).unwrap_err();

            assert!(error.contains("active theme"));
            assert!(error.ends_with("(nothing was written)"));
            assert_eq!(std::fs::read(dir.join("old-name.toml")).unwrap(), old_bytes);
            assert!(!dir.join("new-name.toml").exists());
        }
        let temp = private_temp_dir();
        let dir = temp.path();
        save(dir, "Old Name");
        let (themes, _) = crate::theme_store::scan_dir(dir, None);
        let active_id = themes[0].id().to_string();
        let error = rename_theme(dir, "Old Name", "New Name", Some(&active_id)).unwrap_err();
        assert!(error.contains("active theme"));
        assert!(!dir.join("new-name.toml").exists());
    }

    #[test]
    fn rename_refuses_a_builtin_old_or_new_name() {
        let temp = private_temp_dir();
        let dir = temp.path();
        let builtin = thegn_core::theme::PRESETS[0];
        let old_error = rename_theme(dir, builtin, "New Name", None).unwrap_err();
        assert!(old_error.contains("built-in preset"));
        assert!(old_error.ends_with("(nothing was written)"));

        save(dir, "Old Name");
        let old_bytes = std::fs::read(dir.join("old-name.toml")).unwrap();
        let new_error = rename_theme(dir, "Old Name", builtin, None).unwrap_err();
        assert!(new_error.contains("reserved by a built-in preset"));
        assert!(new_error.ends_with("(nothing was written)"));
        assert_eq!(std::fs::read(dir.join("old-name.toml")).unwrap(), old_bytes);
        assert!(
            !dir.join(format!("{}.toml", thegn_core::util::slugify(builtin)))
                .exists()
        );
    }

    #[test]
    fn rename_refuses_unknown_old_theme() {
        let temp = private_temp_dir();
        let error = rename_theme(temp.path(), "Missing", "New Name", None).unwrap_err();
        assert!(error.contains("unknown user theme `Missing`"));
        assert!(error.ends_with("(nothing was written)"));
        assert!(!temp.path().join("new-name.toml").exists());
    }

    #[test]
    fn rename_refuses_a_name_another_theme_claims() {
        let temp = private_temp_dir();
        let dir = temp.path();
        save(dir, "Old Name");
        save(dir, "Taken");
        let old_bytes = std::fs::read(dir.join("old-name.toml")).unwrap();
        let taken_bytes = std::fs::read(dir.join("taken.toml")).unwrap();

        let error = rename_theme(dir, "Old Name", "Taken", None).unwrap_err();

        // Independent theme IDs (THE-511-S3) refuse on the ID check first.
        assert!(error.contains("it was not overwritten"), "{error}");
        assert!(error.ends_with("(nothing was written)"));
        assert_eq!(std::fs::read(dir.join("old-name.toml")).unwrap(), old_bytes);
        assert_eq!(std::fs::read(dir.join("taken.toml")).unwrap(), taken_bytes);
    }

    #[test]
    fn rename_refuses_a_same_slug_new_name() {
        let temp = private_temp_dir();
        save(temp.path(), "Old Name");
        let old_bytes = std::fs::read(temp.path().join("old-name.toml")).unwrap();

        let error = rename_theme(temp.path(), "Old Name", "old name", None).unwrap_err();

        assert!(error.contains("same storage identity"));
        assert!(error.ends_with("(nothing was written)"));
        assert_eq!(
            std::fs::read(temp.path().join("old-name.toml")).unwrap(),
            old_bytes
        );
        assert!(!temp.path().join("old name.toml").exists());
    }

    #[test]
    fn rename_refuses_an_invalid_new_name() {
        for new in ["", "!!!"] {
            let temp = private_temp_dir();
            save(temp.path(), "Old Name");
            let old_bytes = std::fs::read(temp.path().join("old-name.toml")).unwrap();

            let error = rename_theme(temp.path(), "Old Name", new, None).unwrap_err();

            assert!(error.ends_with("(nothing was written)"));
            assert_eq!(
                std::fs::read(temp.path().join("old-name.toml")).unwrap(),
                old_bytes
            );
            assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn rename_finds_a_theme_past_the_scan_file_cap() {
        let temp = private_temp_dir();
        let dir = temp.path();
        // More files than the bounded scan reads; `zz-old` sorts last.
        for index in 0..=256 {
            let name = format!("t{index:03}");
            std::fs::write(
                dir.join(format!("{name}.toml")),
                theme(&name).to_toml().unwrap(),
            )
            .unwrap();
        }
        save(dir, "zz-old");

        let outcome = rename_theme(dir, "zz-old", "zz-new", Some("prism")).unwrap();

        assert_eq!(outcome.old_removal, OldFileRemoval::Removed);
        assert!(!dir.join("zz-old.toml").exists());
        assert!(dir.join("zz-new.toml").exists());
    }

    #[test]
    fn write_error_with_existing_nothing_written_note_is_not_duplicated() {
        let error = "cannot verify theme identities in /themes: theme directory could not be read: denied; nothing was written".to_owned();

        let wrapped = with_nothing_written_note(error.clone());

        assert_eq!(wrapped, error);
        assert_eq!(wrapped.matches("nothing was written").count(), 1);
    }

    #[test]
    fn rename_leaves_a_changed_old_file_in_place() {
        let temp = private_temp_dir();
        let path = temp.path().join("old-name.toml");
        std::fs::write(&path, b"original").unwrap();
        let expected: [u8; 32] = Sha256::digest(b"original").into();
        assert_eq!(
            remove_if_unchanged(&path, expected, |path| std::fs::remove_file(path)),
            OldFileRemoval::Removed
        );
        assert!(!path.exists());

        std::fs::write(&path, b"original").unwrap();
        let expected: [u8; 32] = Sha256::digest(b"original").into();
        std::fs::write(&path, b"changed").unwrap();
        assert_eq!(
            remove_if_unchanged(&path, expected, |_| Ok(())),
            OldFileRemoval::Changed
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"changed");
        assert_eq!(
            remove_if_unchanged(&temp.path().join("missing.toml"), expected, |_| Ok(()),),
            OldFileRemoval::Changed
        );
    }
}
