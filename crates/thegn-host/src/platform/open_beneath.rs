//! Open a regular file beneath a pinned root without following path components.

use std::fs::File;
use std::io;
use std::path::{Component, Path};

static NEXT_SHIM_STAGE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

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
/// Other Unix platforms pin the root and walk each component with `openat`,
/// refusing symlinks without blocking. Remaining platforms fail closed because
/// this module cannot bind a path lookup to the verified directory handle there.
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
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        open_unix_walk(_root, _rel)
    }
    #[cfg(not(unix))]
    {
        // This platform has no supported beneath-root resolution primitive in
        // this module. Fail closed rather than use a rename-racy component walk.
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "cannot verify root-relative file identity on this platform",
        ))
    }
}

/// Open every component relative to the pinned root directory, refusing a
/// symlink or non-directory in each parent and a non-regular final file.
#[cfg(all(unix, not(target_os = "linux")))]
fn open_unix_walk(root: &File, rel: &Path) -> io::Result<File> {
    let parts: Vec<Component<'_>> = rel.components().collect();
    let Some((Component::Normal(name), parents)) = parts.split_last() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path must contain only normal relative components",
        ));
    };
    let mut dir = root.try_clone()?;
    for component in parents {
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
        dir = openat_unix(&dir, name, flags, 0)?;
    }
    let flags = libc::O_RDONLY
        | libc::O_NOFOLLOW
        | libc::O_NONBLOCK
        | libc::O_NOCTTY
        | libc::O_CLOEXEC;
    let file = openat_unix(&dir, name, flags, 0)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file)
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

/// Open `path` itself as a pinned directory, refusing a symlink at its final
/// component. Later operations run relative to the held descriptor on unix.
pub(crate) fn open_dir(path: &Path) -> io::Result<DirBeneath> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let dir = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)?;
        Ok(DirBeneath { dir })
    }
    #[cfg(not(unix))]
    {
        if !std::fs::symlink_metadata(path)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a directory",
            ));
        }
        Ok(DirBeneath {
            path: path.to_path_buf(),
        })
    }
}

impl DirBeneath {
    /// Open or create a private regular file for append, relative to this
    /// pinned directory. Unix rejects symlinks and non-regular files without
    /// blocking; permissions are applied to the opened handle before return.
    pub(crate) fn open_append_private(&self, name: &std::ffi::OsStr) -> io::Result<File> {
        #[cfg(unix)]
        {
            let file = openat_unix(
                &self.dir,
                name,
                libc::O_WRONLY
                    | libc::O_APPEND
                    | libc::O_CREAT
                    | libc::O_NOFOLLOW
                    | libc::O_NONBLOCK
                    | libc::O_CLOEXEC,
                0o600,
            )?;
            let metadata = file.metadata()?;
            use std::os::unix::fs::MetadataExt;
            let effective_uid = nix::unistd::geteuid().as_raw();
            if !metadata.is_file() || metadata.uid() != effective_uid {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "not a regular file",
                ));
            }
            let fd = std::os::fd::AsRawFd::as_raw_fd(&file);
            // SAFETY: fd is borrowed from the live file descriptor above.
            if unsafe { libc::fchmod(fd, 0o600) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(file)
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let mut options = std::fs::OpenOptions::new();
            options.write(true).append(true).create(true);
            // FILE_FLAG_OPEN_REPARSE_POINT: inspect the entry itself instead
            // of following a reparse point at the final component.
            options.custom_flags(0x0020_0000);
            let file = options.open(self.path.join(name))?;
            if !file.metadata()?.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "not a regular file",
                ));
            }
            Ok(file)
        }
        #[cfg(not(any(unix, windows)))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("secure append unavailable for {}", name.to_string_lossy()),
            ))
        }
    }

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

    /// Install an executable file at `name` from a fresh, exclusively created
    /// stage in this pinned directory. Permissions are applied through the open
    /// handle, so swapping the staging name for a link cannot chmod another
    /// file, and the stage must still name that handle before it is renamed
    /// over `name`. On failure only this invocation's stage is removed.
    pub(crate) fn install_executable(
        &self,
        name: &std::ffi::OsStr,
        bytes: &[u8],
    ) -> io::Result<()> {
        self.install_executable_with(name, bytes, |_| {})
    }

    #[cfg(test)]
    pub(crate) fn install_executable_with_hook(
        &self,
        name: &std::ffi::OsStr,
        bytes: &[u8],
        after_stage: impl FnOnce(&std::ffi::OsStr),
    ) -> io::Result<()> {
        self.install_executable_with(name, bytes, after_stage)
    }

    fn install_executable_with(
        &self,
        name: &std::ffi::OsStr,
        bytes: &[u8],
        after_stage: impl FnOnce(&std::ffi::OsStr),
    ) -> io::Result<()> {
        use std::io::Write;
        let label = name.to_string_lossy();
        let pid = std::process::id();
        for _ in 0..64 {
            let serial = NEXT_SHIM_STAGE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let stage = std::ffi::OsString::from(format!(".{label}.{pid}.{serial}.tmp"));
            let stage_name = stage.as_os_str();
            let mut file = match self.create_new(stage_name) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            };
            let published = (|| -> io::Result<()> {
                file.write_all(bytes)?;
                after_stage(stage_name);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    file.set_permissions(std::fs::Permissions::from_mode(0o755))?;
                }
                if !self.stage_is_same_file(stage_name, &file)? {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "job shim staging file was replaced before publish",
                    ));
                }
                self.rename(stage_name, name)
            })();
            if let Err(error) = published {
                let still_ours = self.stage_is_same_file(stage_name, &file).unwrap_or(false);
                drop(file);
                if still_ours
                    && let Err(cleanup) = self.remove(stage_name)
                {
                    tracing::debug!(
                        %cleanup,
                        "job shim staging file left behind after a failed install"
                    );
                }
                return Err(error);
            }
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate a job shim staging file",
        ))
    }

    #[cfg(unix)]
    fn stage_is_same_file(&self, name: &std::ffi::OsStr, file: &File) -> io::Result<bool> {
        use std::os::fd::AsRawFd;
        let name = component_cstring(name)?;
        // SAFETY: `libc::stat` is a plain C struct valid when zeroed, and
        // `file` stays open for the call.
        let mut opened: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `file` is a live descriptor for the duration of the call.
        if unsafe { libc::fstat(file.as_raw_fd(), &mut opened) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `libc::stat` is a plain C struct valid when zeroed.
        let mut named: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: the pinned directory descriptor stays open for the call and
        // `name` is one NUL-terminated component.
        if unsafe {
            libc::fstatat(
                self.dir.as_raw_fd(),
                name.as_ptr(),
                &mut named,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(named.st_mode & libc::S_IFMT == libc::S_IFREG
            && opened.st_dev == named.st_dev
            && opened.st_ino == named.st_ino)
    }

    #[cfg(not(unix))]
    fn stage_is_same_file(&self, _name: &std::ffi::OsStr, _file: &File) -> io::Result<bool> {
        Ok(true)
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
