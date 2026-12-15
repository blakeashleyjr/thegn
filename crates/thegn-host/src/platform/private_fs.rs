//! Owner-private filesystem creation for agent executable-config pins. Unix
//! applies modes at creation (dirs 0700, files `O_CREAT|O_EXCL` 0600); other
//! platforms rely on their native file policy.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// `create_dir_all` with 0700 on every directory it creates.
pub(crate) fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// Create one directory (0700); `Ok(false)` if it already exists.
pub(crate) fn create_private_dir(path: &Path) -> std::io::Result<bool> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
    }
}

/// Publish a file with `contents` and mode 0600; `Ok(false)` if the destination
/// already exists. Contents are written and synced to a same-directory
/// temporary file before an atomic no-clobber publication.
pub(crate) fn create_private_file_excl(path: &Path, contents: &str) -> std::io::Result<bool> {
    create_private_file_excl_with(path, |file| {
        file.write_all(contents.as_bytes())?;
        file.sync_all()
    })
}

fn create_private_file_excl_with(
    path: &Path,
    fill: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<bool> {
    let (temporary_path, mut file) = create_temporary_file(path)?;
    let result = fill(&mut file);
    drop(file);
    if let Err(error) = result {
        remove_temporary_file(&temporary_path);
        return Err(error);
    }

    match std::fs::hard_link(&temporary_path, path) {
        Ok(()) => {
            remove_temporary_file(&temporary_path);
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            remove_temporary_file(&temporary_path);
            Ok(false)
        }
        Err(error) => {
            remove_temporary_file(&temporary_path);
            Err(error)
        }
    }
}

fn create_temporary_file(path: &Path) -> std::io::Result<(PathBuf, std::fs::File)> {
    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if path.file_name().is_none() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "file path has no name",
        ));
    }
    loop {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let temporary_path = parent.join(format!(".thegn-{}-{id}.tmp", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&temporary_path) {
            Ok(file) => return Ok((temporary_path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

fn remove_temporary_file(path: &Path) {
    if let Err(error) = std::fs::remove_file(path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(
                path = %path.display(),
                error = %error,
                "could not remove temporary private file"
            );
        }
    }
}

/// Permission bits of `path`, or `None` where the platform has no mode bits.
#[cfg(test)]
pub(crate) fn mode_bits(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .ok()
            .map(|m| m.permissions().mode() & 0o777)
    }
    #[cfg(not(unix))]
    {
        let _unused = path;
        None
    }
}

/// Create a dangling symlink for tests; `Ok(false)` where unsupported.
#[cfg(test)]
pub(crate) fn symlink_for_test(target: &str, link: &Path) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).map(|()| true)
    }
    #[cfg(not(unix))]
    {
        let _unused = (target, link);
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_write_preserves_config_installed_before_publication() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let error = create_private_file_excl_with(&path, |file| {
            file.write_all(b"{")?;
            let replacement = dir.path().join("settings.saved");
            std::fs::write(&replacement, "user config")?;
            std::fs::rename(&replacement, &path)?;
            Err(std::io::Error::other("disk full"))
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "disk full");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "user config");
        std::fs::remove_file(&path).unwrap();
        assert!(create_private_file_excl(&path, "{}").unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");
    }
}
