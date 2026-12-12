//! Open a regular file beneath a pinned root without following path components.

use std::fs::File;
use std::io;
use std::path::{Component, Path};

/// A selected file whose later open must still identify the same regular file
/// beneath the same permitted root.
pub(crate) struct SelectedRegularFile {
    root: std::path::PathBuf,
    rel: std::path::PathBuf,
    root_identity: same_file::Handle,
    identity: same_file::Handle,
}

impl SelectedRegularFile {
    /// Open the selected file again and reject disappearance, replacement, or
    /// an entry that no longer resolves to the selected identity.
    pub(crate) fn open(&self) -> io::Result<File> {
        let root = open_root(&self.root)?;
        if same_file::Handle::from_file(root.try_clone()?)? != self.root_identity {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "allowed root identity changed before open",
            ));
        }
        let file = open_from_root(&root, &self.rel)?;
        if same_file::Handle::from_file(file.try_clone()?)? != self.identity {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "selected source identity changed before open",
            ));
        }
        Ok(file)
    }
}

/// Select an already-resolved path relative to an allowed root. Callers may
/// canonicalize a deliberate symlink alias first, then pass its resolved path
/// and the matching canonical root here.
pub(crate) fn select_regular_beneath(root: &Path, rel: &Path) -> io::Result<SelectedRegularFile> {
    let canonical_root = root.canonicalize()?;
    let root_file = open_root(&canonical_root)?;
    let root_identity = same_file::Handle::from_file(root_file.try_clone()?)?;
    let file = open_from_root(&root_file, rel)?;
    let identity = same_file::Handle::from_file(file)?;
    Ok(SelectedRegularFile {
        root: canonical_root,
        rel: rel.to_path_buf(),
        root_identity,
        identity,
    })
}

/// Open a regular file beneath `root`, refusing absolute paths and traversal.
///
/// Linux uses one `openat2` lookup with beneath-root and no-symlink resolution.
/// Other platforms fail closed because this module cannot bind a path lookup
/// to the verified directory handle there.
pub(crate) fn open_regular_beneath(root: &Path, rel: &Path) -> io::Result<File> {
    validate_relative(rel)?;
    let root = open_root(root)?;
    open_from_root(&root, rel)
}

fn open_root(root: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(root)
    }
    #[cfg(not(unix))]
    {
        let canonical_root = root.canonicalize()?;
        let file = std::fs::File::open(&canonical_root)?;
        if !file.metadata()?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "root is not a directory",
            ));
        }
        Ok(file)
    }
}

fn open_from_root(_root: &File, _rel: &Path) -> io::Result<File> {
    validate_relative(_rel)?;
    #[cfg(target_os = "linux")]
    {
        open_linux(_root, _rel)
    }
    #[cfg(not(target_os = "linux"))]
    {
        // This platform has no supported beneath-root resolution primitive in
        // this module. Fail closed rather than use a rename-racy component walk.
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "cannot verify root-relative file identity on this platform",
        ))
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

#[cfg(target_os = "linux")]
fn open_linux(root: &File, rel: &Path) -> io::Result<File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }
    let path = CString::new(rel.as_os_str().as_bytes()).map_err(io::Error::other)?;
    let how = OpenHow {
        flags: (libc::O_RDONLY
            | libc::O_NOFOLLOW
            | libc::O_NONBLOCK
            | libc::O_NOCTTY
            | libc::O_CLOEXEC) as u64,
        mode: 0,
        // RESOLVE_NO_MAGICLINKS | RESOLVE_NO_SYMLINKS | RESOLVE_BENEATH.
        resolve: 0x02 | 0x04 | 0x08,
    };
    // SAFETY: the root descriptor is live, path is NUL-terminated, and `how`
    // matches the Linux open_how ABI. openat2 performs the entire lookup under
    // the pinned root, including concurrent directory renames.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root.as_raw_fd(),
            path.as_ptr(),
            &how,
            std::mem::size_of::<OpenHow>(),
        ) as libc::c_int
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful openat2 returned a new, exclusively owned descriptor.
    let file = unsafe { File::from_raw_fd(fd) };
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file)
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

    #[cfg(target_os = "linux")]
    #[test]
    fn selected_file_rejects_root_replacement_even_when_file_identity_is_kept() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("allowed");
        std::fs::create_dir(&root).unwrap();
        let source = root.join("selected");
        std::fs::write(&source, b"same inode").unwrap();
        let selected = select_regular_beneath(&root, Path::new("selected")).unwrap();

        let moved_root = parent.path().join("moved");
        std::fs::rename(&root, &moved_root).unwrap();
        std::fs::create_dir(&root).unwrap();
        std::fs::rename(moved_root.join("selected"), root.join("selected")).unwrap();

        let error = selected.open().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }
}
