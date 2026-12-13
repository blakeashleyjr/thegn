//! Owner-private filesystem creation for agent executable-config pins. Unix
//! applies modes at creation (dirs 0700, files `O_CREAT|O_EXCL` 0600); other
//! platforms rely on their native file policy.

use std::io::Write;
use std::path::Path;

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

/// Create a file with `O_CREAT|O_EXCL` (0600) holding `contents`; `Ok(false)`
/// if it already exists. A file this call created but could not fully write
/// is removed again, so a later call does not mistake a truncated file for a
/// finished one.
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
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(mut file) => match fill(&mut file) {
            Ok(()) => Ok(true),
            Err(error) => {
                drop(file);
                if let Err(remove) = std::fs::remove_file(path) {
                    tracing::warn!(
                        path = %path.display(),
                        error = %remove,
                        "could not remove partially written private file"
                    );
                }
                Err(error)
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error),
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
    fn failed_write_removes_the_partial_file_so_a_retry_recreates_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let error = create_private_file_excl_with(&path, |file| {
            file.write_all(b"{")?;
            Err(std::io::Error::other("disk full"))
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "disk full");
        assert!(
            !path.exists(),
            "a truncated file must not survive to be taken as finished"
        );
        assert!(create_private_file_excl(&path, "{}").unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");
    }
}
