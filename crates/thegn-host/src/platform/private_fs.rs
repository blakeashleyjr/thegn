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
/// if it already exists.
pub(crate) fn create_private_file_excl(path: &Path, contents: &str) -> std::io::Result<bool> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(mut file) => {
            file.write_all(contents.as_bytes())?;
            file.sync_all()?;
            Ok(true)
        }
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
