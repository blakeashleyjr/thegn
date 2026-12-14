//! Open a regular file beneath a pinned root without following path components.

use std::fs::File;
use std::io;
use std::path::{Component, Path};

/// Open a regular file beneath `root`, refusing absolute paths and traversal.
///
/// Unix walks with `openat` and `O_NOFOLLOW` for every component. Other
/// platforms retain the root-relative path check and the platform helper's
/// final-component protection, which is weaker than the Unix walk.
pub(crate) fn open_regular_beneath(root: &Path, rel: &Path) -> io::Result<File> {
    validate_relative(rel)?;
    #[cfg(unix)]
    {
        open_unix(root, rel)
    }
    #[cfg(not(unix))]
    {
        let path = root.join(rel);
        let file = crate::platform::open_read_nonblocking_nofollow(&path)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        Ok(file)
    }
}

fn validate_relative(rel: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        if rel
            .as_os_str()
            .as_bytes()
            .split(|byte| *byte == b'/')
            .any(|part| part.is_empty() || part == b"." || part == b"..")
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path must contain only normal relative components",
            ));
        }
    }
    #[cfg(not(unix))]
    {
        if rel
            .to_string_lossy()
            .split(|character| character == '/' || character == '\\')
            .any(|part| part == "." || part == "..")
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path must contain only normal relative components",
            ));
        }
    }
    if rel.as_os_str().is_empty()
        || rel.is_absolute()
        || rel
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path must contain only normal relative components",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn open_unix(root: &Path, rel: &Path) -> io::Result<File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;

    let mut parent = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(root)?;
    let parts = rel.components().collect::<Vec<_>>();
    for component in &parts[..parts.len() - 1] {
        let Component::Normal(name) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path must contain only normal relative components",
            ));
        };
        let name = CString::new(name.as_bytes()).map_err(io::Error::other)?;
        let flags = libc::O_RDONLY
            | libc::O_DIRECTORY
            | libc::O_NOFOLLOW
            | libc::O_CLOEXEC
            | libc::O_NONBLOCK;
        // SAFETY: parent remains alive, and name is one NUL-terminated component.
        let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful openat returned a new, exclusively owned descriptor.
        parent = unsafe { File::from_raw_fd(fd) };
    }

    let Component::Normal(name) = parts[parts.len() - 1] else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path must end in a normal component",
        ));
    };
    let name = CString::new(name.as_bytes()).map_err(io::Error::other)?;
    let flags =
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC;
    // SAFETY: parent remains alive, and name is one NUL-terminated component.
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful openat returned a new, exclusively owned descriptor.
    let file = unsafe { File::from_raw_fd(fd) };
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file)
}

/// A directory beneath a pinned root, held open so later reads and writes
/// inside it cannot be redirected by a concurrent path swap.
///
/// Unix opens the root, then walks every component with `openat` and
/// `O_DIRECTORY | O_NOFOLLOW`, so a symlink anywhere in the walk is refused and
/// every later operation is relative to the held descriptor (`openat`,
/// `renameat`). Other platforms keep the path-based behaviour and its
/// check-then-use window.
pub(crate) struct DirBeneath {
    #[cfg(unix)]
    dir: File,
    #[cfg(not(unix))]
    path: std::path::PathBuf,
}

/// Open the directory `rel` beneath `root`; an empty `rel` opens `root`.
pub(crate) fn open_dir_beneath(root: &Path, rel: &Path) -> io::Result<DirBeneath> {
    if !rel.as_os_str().is_empty() {
        validate_relative(rel)?;
    }
    #[cfg(unix)]
    {
        let parts = rel.components().collect::<Vec<_>>();
        Ok(DirBeneath {
            dir: walk_dirs_unix(root, &parts)?,
        })
    }
    #[cfg(not(unix))]
    {
        let path = root.join(rel);
        if !std::fs::symlink_metadata(&path)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a directory",
            ));
        }
        Ok(DirBeneath { path })
    }
}

impl DirBeneath {
    /// Read the regular file `name` in this directory without following a
    /// final-component symlink. Returns its bytes and permissions, both taken
    /// from the one opened descriptor.
    pub(crate) fn read_regular(
        &self,
        name: &std::ffi::OsStr,
    ) -> io::Result<(Vec<u8>, std::fs::Permissions)> {
        use std::io::Read;
        let mut file = self.open_regular(name)?;
        let perms = file.metadata()?.permissions();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok((bytes, perms))
    }

    #[cfg(unix)]
    fn open_regular(&self, name: &std::ffi::OsStr) -> io::Result<File> {
        let flags =
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC;
        let file = openat_unix(&self.dir, name, flags, 0)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        Ok(file)
    }

    #[cfg(not(unix))]
    fn open_regular(&self, name: &std::ffi::OsStr) -> io::Result<File> {
        let file = crate::platform::open_read_nonblocking_nofollow(&self.path.join(name))?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        Ok(file)
    }

    /// Atomically replace `name` in this directory: create `tmp_name`
    /// exclusively, write and sync `bytes`, apply `perms` (best-effort), then
    /// rename over `name`. The temp file is removed if the rename fails.
    pub(crate) fn replace_atomically(
        &self,
        name: &std::ffi::OsStr,
        tmp_name: &std::ffi::OsStr,
        bytes: &[u8],
        perms: Option<&std::fs::Permissions>,
    ) -> io::Result<()> {
        use std::io::Write;
        {
            let mut tmp = self.create_new(tmp_name)?;
            let written = tmp.write_all(bytes).and_then(|()| tmp.sync_all());
            if let Err(e) = written {
                drop(tmp);
                self.remove_temp(tmp_name);
                return Err(e);
            }
            // best-effort: a filesystem that refuses chmod must not fail an
            // otherwise-good replacement; the new file keeps the create mode.
            if let Some(perms) = perms
                && let Err(error) = tmp.set_permissions(perms.clone())
            {
                tracing::debug!(%error, "replacement kept its create mode; chmod refused");
            }
        }
        match self.rename(tmp_name, name) {
            Ok(()) => Ok(()),
            Err(e) => {
                self.remove_temp(tmp_name);
                Err(e)
            }
        }
    }

    /// Best-effort cleanup of a temp file after a failed replacement: the
    /// original error is what the caller reports, so a failed removal is only
    /// logged.
    fn remove_temp(&self, tmp_name: &std::ffi::OsStr) {
        if let Err(error) = self.remove(tmp_name) {
            tracing::debug!(%error, "temp file left behind after a failed replacement");
        }
    }

    #[cfg(unix)]
    fn create_new(&self, name: &std::ffi::OsStr) -> io::Result<File> {
        let flags = libc::O_WRONLY
            | libc::O_CREAT
            | libc::O_EXCL
            | libc::O_NOFOLLOW
            | libc::O_NOCTTY
            | libc::O_CLOEXEC;
        openat_unix(&self.dir, name, flags, 0o666)
    }

    #[cfg(not(unix))]
    fn create_new(&self, name: &std::ffi::OsStr) -> io::Result<File> {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.path.join(name))
    }

    #[cfg(unix)]
    fn rename(&self, from: &std::ffi::OsStr, to: &std::ffi::OsStr) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let from = component_cstring(from)?;
        let to = component_cstring(to)?;
        let dir = self.dir.as_raw_fd();
        // SAFETY: the directory descriptor stays alive for the call, and both
        // names are single NUL-terminated components.
        if unsafe { libc::renameat(dir, from.as_ptr(), dir, to.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(not(unix))]
    fn rename(&self, from: &std::ffi::OsStr, to: &std::ffi::OsStr) -> io::Result<()> {
        std::fs::rename(self.path.join(from), self.path.join(to))
    }

    #[cfg(unix)]
    fn remove(&self, name: &std::ffi::OsStr) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let name = component_cstring(name)?;
        // SAFETY: the directory descriptor stays alive for the call, and name
        // is one NUL-terminated component.
        if unsafe { libc::unlinkat(self.dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(not(unix))]
    fn remove(&self, name: &std::ffi::OsStr) -> io::Result<()> {
        std::fs::remove_file(self.path.join(name))
    }
}

/// One path component as a C string, refusing separators and `.`/`..`.
#[cfg(unix)]
fn component_cstring(name: &std::ffi::OsStr) -> io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes == b"." || bytes == b".." || bytes.contains(&b'/') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "name must be a single normal component",
        ));
    }
    std::ffi::CString::new(bytes).map_err(io::Error::other)
}

#[cfg(unix)]
fn openat_unix(
    dir: &File,
    name: &std::ffi::OsStr,
    flags: libc::c_int,
    mode: libc::c_uint,
) -> io::Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let name = component_cstring(name)?;
    // SAFETY: dir remains alive, and name is one NUL-terminated component.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, mode) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful openat returned a new, exclusively owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Open `root`, then each of `parts` as a directory, never following a
/// symlink in any component.
#[cfg(unix)]
fn walk_dirs_unix(root: &Path, parts: &[Component<'_>]) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    let mut parent = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(root)?;
    for component in parts {
        let Component::Normal(name) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path must contain only normal relative components",
            ));
        };
        let flags = libc::O_RDONLY
            | libc::O_DIRECTORY
            | libc::O_NOFOLLOW
            | libc::O_CLOEXEC
            | libc::O_NONBLOCK;
        parent = openat_unix(&parent, name, flags, 0)?;
    }
    Ok(parent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_relative_and_empty_paths() {
        let root = tempfile::tempdir().unwrap();
        for rel in [Path::new(""), Path::new("../secret"), Path::new("/secret")] {
            assert_eq!(
                open_regular_beneath(root.path(), rel).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_dot_components() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(
            open_regular_beneath(root.path(), Path::new("sub/./secret"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[cfg(unix)]
    #[test]
    fn pinned_directory_keeps_replacement_inside_selected_entry_after_swap() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("root");
        let outside = base.path().join("outside");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(root.join("sub/a.txt"), "foo\n").unwrap();
        std::fs::write(outside.join("a.txt"), "foo\n").unwrap();

        let dir = open_dir_beneath(&root, Path::new("sub")).unwrap();
        std::fs::rename(root.join("sub"), root.join("sub.orig")).unwrap();
        crate::platform::symlink_dir_for_test(&outside, &root.join("sub")).unwrap();

        let (content, perms) = dir.read_regular(std::ffi::OsStr::new("a.txt")).unwrap();
        assert_eq!(content, b"foo\n");
        dir.replace_atomically(
            std::ffi::OsStr::new("a.txt"),
            std::ffi::OsStr::new(".a.txt.test.tmp"),
            b"BAR\n",
            Some(&perms),
        )
        .unwrap();

        assert_eq!(std::fs::read(outside.join("a.txt")).unwrap(), b"foo\n");
        assert_eq!(
            std::fs::read(root.join("sub.orig/a.txt")).unwrap(),
            b"BAR\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlink_swap_before_checked_directory_is_opened() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("root");
        let outside = base.path().join("outside");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::rename(root.join("sub"), root.join("sub.orig")).unwrap();
        crate::platform::symlink_dir_for_test(&outside, &root.join("sub")).unwrap();

        assert!(open_dir_beneath(&root, Path::new("sub")).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_path_fallback_replaces_file_in_selected_directory() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("sub")).unwrap();
        std::fs::write(root.path().join("sub/a.txt"), "foo\n").unwrap();

        let dir = open_dir_beneath(root.path(), Path::new("sub")).unwrap();
        let (content, perms) = dir.read_regular(std::ffi::OsStr::new("a.txt")).unwrap();
        assert_eq!(content, b"foo\n");
        dir.replace_atomically(
            std::ffi::OsStr::new("a.txt"),
            std::ffi::OsStr::new(".a.txt.test.tmp"),
            b"BAR\n",
            Some(&perms),
        )
        .unwrap();

        assert_eq!(
            std::fs::read(root.path().join("sub/a.txt")).unwrap(),
            b"BAR\n"
        );
    }
}
