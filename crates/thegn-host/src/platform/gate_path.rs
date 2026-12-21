//! Descriptor-relative gate-state admission and no-follow recursive removal.
//!
//! `Directory::remove_tree` removes descendants through retained directory
//! descriptors and unlinks the leaf through its retained parent descriptor.
//!
//! Pins and rechecks detect observed replacement; advisory locking is not a
//! filesystem lease against an arbitrary hostile process with the same UID.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};

/// Return whether a regular file has any executable bit on platforms with
/// Unix mode semantics. Other platforms have no portable Git executable-bit
/// equivalent, so callers compare content and kind there.
pub(crate) fn executable_bit(_metadata: &std::fs::Metadata) -> Option<bool> {
    #[cfg(unix)]
    {
        Some(_metadata.mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

pub(crate) struct Directory {
    path: PathBuf,
    #[cfg_attr(not(unix), allow(dead_code))]
    pins: Vec<(PathBuf, File, bool)>,
}

pub(crate) struct Regular {
    #[cfg_attr(not(unix), allow(dead_code))]
    parent: Directory,
    #[cfg_attr(not(unix), allow(dead_code))]
    path: PathBuf,
    file: File,
}

pub(crate) struct Lock(Regular);

/// An exclusively-created private scratch directory whose filesystem identity
/// is retained and rechecked for its whole lifetime. Unsupported platforms
/// fail closed until they have a no-follow directory-handle implementation.
pub(crate) struct ScratchDirectory(Directory);

impl ScratchDirectory {
    pub(crate) fn create(prefix: &str) -> io::Result<Self> {
        let result = (|| {
            if !verified_workspace_supported() {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "verified scratch directories are unsupported on this platform",
                ));
            }
            let parent = std::fs::canonicalize(std::env::temp_dir())?;
            let temporary = tempfile::Builder::new().prefix(prefix).tempdir_in(parent)?;
            #[cfg(unix)]
            std::fs::set_permissions(temporary.path(), std::fs::Permissions::from_mode(0o700))?;
            let directory = Directory::open(temporary.path(), Some(temporary.path()))?;
            let scratch = Self(directory);
            scratch.verify()?;
            // Keep only after the no-follow descriptor and identity checks succeed.
            drop(temporary.keep());
            Ok(scratch)
        })();
        if result
            .as_ref()
            .is_err_and(|error| error.kind() == io::ErrorKind::Unsupported)
        {
            static WARNED_UNSUPPORTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
            WARNED_UNSUPPORTED.get_or_init(|| {
                tracing::warn!(
                    target: "thegn::integrate",
                    "secure scratch worktrees are unsupported on this platform; merge-driver and lockfile-regeneration resolution are disabled"
                );
            });
        }
        result
    }

    pub(crate) fn path(&self) -> &Path {
        self.0.path()
    }

    pub(crate) fn verify(&self) -> io::Result<()> {
        self.0.verify()?;
        #[cfg(unix)]
        {
            let metadata = self.0.pins.last().unwrap().1.metadata()?;
            if metadata.mode() & 0o777 != 0o700 {
                return Err(refused("scratch directory permissions are not owner-only"));
            }
        }
        Ok(())
    }

    /// Remove an empty scratch directory by identity on the add-failure path.
    /// Populated worktrees are removed through `remove_tree`.
    pub(crate) fn remove_empty(self) -> io::Result<()> {
        self.verify()?;
        std::fs::remove_dir(self.path())
    }

    /// Remove a private tree using only descriptor-relative operations. The
    /// leaf name is checked against its pinned identity immediately before
    /// `unlinkat`; a concurrent same-UID swap at that final point can only
    /// remove an empty replacement directory (`AT_REMOVEDIR`), never walk it.
    pub(crate) fn remove_tree(&self) -> io::Result<()> {
        self.verify()?;
        self.0.remove_tree()
    }
}

/// Whether the descriptor-relative verified gate workspace is available.
///
/// The current admission implementation is intentionally Unix-only. Callers
/// must select a private throwaway gate before touching the shared reused
/// state when this is false; they must never interpret this as permission to
/// continue without an exclusion mechanism. Windows verified file/directory
/// admission remains a follow-up platform-security workstream.
pub(crate) const fn verified_workspace_supported() -> bool {
    cfg!(unix)
}

#[cfg(test)]
pub(crate) fn history_test_symlink(_original: &Path, _link: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(_original, _link)
    }
    #[cfg(not(unix))]
    {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

#[cfg(test)]
pub(crate) fn history_test_nonunicode() -> Option<std::ffi::OsString> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(std::ffi::OsString::from_vec(vec![255]))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

fn refused(message: &'static str) -> io::Error {
    io::Error::other(message)
}

#[cfg(unix)]
fn directory_metadata(path: &Path, meta: &std::fs::Metadata, private: bool) -> io::Result<()> {
    // SAFETY: geteuid has no memory arguments.
    let uid = unsafe { libc::geteuid() };
    let owner = meta.uid();
    let writable = meta.mode() & 0o022 != 0;
    // MetadataExt::mode is u32; libc::mode_t is narrower on Apple/BSD.
    let root_sticky = owner == 0 && meta.mode() & 0o1000_u32 != 0;
    if !meta.is_dir()
        || (owner != uid && owner != 0)
        || (private && owner != uid)
        || (writable && (private || !root_sticky))
    {
        return Err(io::Error::other(format!(
            "gate directory ownership or permissions are unsafe: path {path:?}, \
             owner uid {owner}, mode {:o}",
            meta.mode() & 0o7777
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(unix)]
fn safe_regular(is_file: bool, owner: u32, expected_owner: u32, links: u64, mode: u32) -> bool {
    is_file && owner == expected_owner && links == 1 && mode & 0o022 == 0
}

impl Directory {
    /// Only missing components at/below `create_from` may be created. Existing
    /// ancestor symlinks are refused, not silently canonicalized and adopted.
    #[cfg_attr(not(unix), allow(unused_variables))]
    pub(crate) fn open(path: &Path, create_from: Option<&Path>) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::fd::{AsRawFd, FromRawFd};
            use std::os::unix::ffi::OsStrExt;
            use std::path::Component;
            if !path.is_absolute() {
                return Err(refused("gate path must be absolute"));
            }
            let mut at = PathBuf::from("/");
            let mut pins = vec![(at.clone(), File::open("/")?, false)];
            for part in path.components().skip(1) {
                let Component::Normal(part) = part else {
                    return Err(refused("gate path is not canonical"));
                };
                at.push(part);
                let name = CString::new(part.as_bytes()).map_err(io::Error::other)?;
                let parent = pins.last().unwrap().1.as_raw_fd();
                let flags = libc::O_RDONLY
                    | libc::O_CLOEXEC
                    | libc::O_NOFOLLOW
                    | libc::O_DIRECTORY
                    | libc::O_NONBLOCK;
                // SAFETY: parent is retained, name is one terminated component.
                let mut fd = unsafe { libc::openat(parent, name.as_ptr(), flags) };
                if fd < 0
                    && io::Error::last_os_error().kind() == io::ErrorKind::NotFound
                    && create_from.is_some_and(|root| at.starts_with(root))
                {
                    // SAFETY: same pinned parent and single component as above.
                    let created = unsafe { libc::mkdirat(parent, name.as_ptr(), 0o700) };
                    if created != 0
                        && io::Error::last_os_error().kind() != io::ErrorKind::AlreadyExists
                    {
                        return Err(io::Error::last_os_error());
                    }
                    // SAFETY: reopen with NOFOLLOW even if a concurrent creator won.
                    fd = unsafe { libc::openat(parent, name.as_ptr(), flags) };
                }
                if fd < 0 {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: openat returned an exclusively owned descriptor.
                let file = unsafe { File::from_raw_fd(fd) };
                directory_metadata(
                    &at,
                    &file.metadata()?,
                    create_from.is_some_and(|root| at.starts_with(root)),
                )?;
                pins.push((
                    at.clone(),
                    file,
                    create_from.is_some_and(|root| at.starts_with(root)),
                ));
            }
            if at.as_os_str() != path.as_os_str() {
                return Err(refused("gate path is not canonical"));
            }
            let this = Self { path: at, pins };
            this.verify()?;
            Ok(this)
        }
        #[cfg(not(unix))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "verified local gate state is unsupported on this platform",
            ))
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn verify(&self) -> io::Result<()> {
        #[cfg(unix)]
        {
            for (path, file, private) in &self.pins {
                let current = std::fs::symlink_metadata(path)?;
                directory_metadata(path, &current, *private)?;
                if !same_file(&file.metadata()?, &current) {
                    return Err(refused("gate directory identity changed"));
                }
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "verified local gate state is unsupported on this platform",
            ))
        }
    }

    /// Recursively unlink entries below the retained leaf fd without ever
    /// following a symlink or resolving a descendant pathname.
    #[cfg_attr(not(unix), allow(unused_variables))]
    pub(crate) fn remove_tree(&self) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::fd::AsRawFd;
            use std::os::unix::ffi::OsStrExt;

            self.verify()?;
            if self.pins.len() < 2 {
                return Err(refused("filesystem root cannot be removed"));
            }
            let root_meta = self.pins.last().unwrap().1.metadata()?;
            // SAFETY: geteuid has no memory arguments.
            let owner = unsafe { libc::geteuid() };
            if root_meta.uid() != owner {
                return Err(refused("directory removal root has a foreign owner"));
            }
            remove_directory_contents(self.fd(), root_meta.dev(), owner, 0)?;

            let parent = &self.pins[self.pins.len() - 2].1;
            let name = CString::new(self.path.file_name().unwrap().as_bytes())
                .map_err(io::Error::other)?;
            // SAFETY: a zeroed libc::stat is a valid output buffer for fstatat;
            // parent remains pinned and name is one terminated component.
            let mut current: libc::stat = unsafe { std::mem::zeroed() };
            // SAFETY: current is writable and the descriptor/name are valid.
            if unsafe {
                libc::fstatat(
                    parent.as_raw_fd(),
                    name.as_ptr(),
                    &mut current,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } != 0
            {
                return Err(io::Error::last_os_error());
            }
            if current.st_dev != root_meta.dev() as libc::dev_t
                || current.st_ino != root_meta.ino() as libc::ino_t
            {
                return Err(refused("directory removal leaf identity changed"));
            }
            // SAFETY: parent is pinned and name is a single leaf. REMOVEDIR
            // cannot recursively traverse a replacement directory.
            if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) } != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "verified directory removal is unsupported on this platform",
            ))
        }
    }

    #[cfg(unix)]
    fn fd(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd;
        self.pins.last().unwrap().1.as_raw_fd()
    }

    #[cfg(unix)]
    fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            path: self.path.clone(),
            pins: self
                .pins
                .iter()
                .map(|(path, file, private)| Ok((path.clone(), file.try_clone()?, *private)))
                .collect::<io::Result<_>>()?,
        })
    }
}

#[cfg(unix)]
fn remove_directory_contents(
    directory_fd: std::os::fd::RawFd,
    root_device: u64,
    owner: u32,
    depth: usize,
) -> io::Result<()> {
    use std::ffi::{CStr, CString};
    use std::os::fd::AsRawFd;
    #[cfg(not(target_os = "linux"))]
    use std::os::fd::FromRawFd;

    if depth > 256 {
        return Err(refused("directory removal depth limit exceeded"));
    }
    // SAFETY: directory_fd is retained by the caller; dup creates an owned fd
    // for fdopendir, which takes ownership of it on success.
    let duplicate = unsafe { libc::dup(directory_fd) };
    if duplicate < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: duplicate is a valid newly owned descriptor.
    let stream = unsafe { libc::fdopendir(duplicate) };
    if stream.is_null() {
        let error = io::Error::last_os_error();
        // SAFETY: fdopendir failed, so ownership of duplicate was not consumed.
        unsafe { libc::close(duplicate) };
        return Err(error);
    }
    // SAFETY: stream is live; the dup shares the caller's file offset, so rewind.
    unsafe { libc::rewinddir(stream) };
    let mut names = Vec::new();
    loop {
        // SAFETY: stream is a live DIR pointer owned until closedir below.
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            break;
        }
        // SAFETY: readdir returns a NUL-terminated d_name in the live entry.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if name.to_bytes() != b"." && name.to_bytes() != b".." {
            names.push(name.to_bytes().to_vec());
        }
    }
    // SAFETY: stream is the unique DIR pointer returned by fdopendir.
    if unsafe { libc::closedir(stream) } != 0 {
        return Err(io::Error::last_os_error());
    }

    for bytes in names {
        let name = CString::new(bytes).map_err(io::Error::other)?;
        // SAFETY: a zeroed libc::stat is a valid output buffer for fstatat;
        // directory_fd is pinned and name is one terminated component.
        let mut metadata: libc::stat = unsafe { std::mem::zeroed() };
        #[cfg(not(target_os = "linux"))]
        // SAFETY: same valid output buffer shape as metadata above.
        let mut current: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: metadata is writable and arguments are valid.
        if unsafe {
            libc::fstatat(
                directory_fd,
                name.as_ptr(),
                &mut metadata,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        if metadata.st_mode & libc::S_IFMT == libc::S_IFDIR {
            if metadata.st_dev as u64 != root_device || metadata.st_uid != owner {
                return Err(refused("directory removal found a mount or foreign owner"));
            }
            #[cfg(target_os = "linux")]
            let child = open_and_repair_child_directory(
                directory_fd,
                &name,
                &metadata,
                root_device,
                owner,
            )?;

            #[cfg(not(target_os = "linux"))]
            let child = {
                // Repair only when the child lacks owner read or search access.
                // Other Unix platforms keep their native no-follow operation.
                if metadata.st_mode & 0o700 != 0o700 {
                    // SAFETY: directory_fd is pinned and name is one entry component.
                    if unsafe {
                        libc::fchmodat(
                            directory_fd,
                            name.as_ptr(),
                            0o700,
                            libc::AT_SYMLINK_NOFOLLOW,
                        )
                    } != 0
                    {
                        return Err(io::Error::last_os_error());
                    }
                }
                // Verify the repaired path still names the observed directory.
                // SAFETY: current is writable and the descriptor/name are valid.
                if unsafe {
                    libc::fstatat(
                        directory_fd,
                        name.as_ptr(),
                        &mut current,
                        libc::AT_SYMLINK_NOFOLLOW,
                    )
                } != 0
                {
                    return Err(io::Error::last_os_error());
                }
                if !same_stat_identity(&current, &metadata, owner) {
                    return Err(refused("directory removal child identity changed"));
                }
                // SAFETY: parent is pinned; no-follow and directory-only flags
                // prevent opening a symlink or non-directory.
                let child_fd = unsafe {
                    libc::openat(
                        directory_fd,
                        name.as_ptr(),
                        libc::O_RDONLY
                            | libc::O_DIRECTORY
                            | libc::O_NOFOLLOW
                            | libc::O_CLOEXEC
                            | libc::O_NONBLOCK,
                    )
                };
                if child_fd < 0 {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: openat returned a new owned descriptor.
                let child = unsafe { std::fs::File::from_raw_fd(child_fd) };
                let opened = child.metadata()?;
                if opened.dev() != metadata.st_dev as u64
                    || opened.ino() != metadata.st_ino as u64
                    || opened.uid() != owner
                {
                    return Err(refused("directory removal child identity changed"));
                }
                child
            };
            remove_directory_contents(child.as_raw_fd(), root_device, owner, depth + 1)?;
            unlink_entry(directory_fd, &name, true)?;
        } else {
            // Files, symlinks and special files are unlinked as leaves; no
            // open operation is performed on them.
            unlink_entry(directory_fd, &name, false)?;
        }
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "linux")))]
fn same_stat_identity(current: &libc::stat, expected: &libc::stat, owner: u32) -> bool {
    current.st_dev == expected.st_dev
        && current.st_ino == expected.st_ino
        && current.st_uid == owner
        && current.st_mode & libc::S_IFMT == libc::S_IFDIR
}

#[cfg(target_os = "linux")]
fn open_and_repair_child_directory(
    parent_fd: std::os::fd::RawFd,
    name: &std::ffi::CStr,
    observed: &libc::stat,
    root_device: u64,
    owner: u32,
) -> io::Result<std::fs::File> {
    use std::os::fd::{AsRawFd, FromRawFd};

    // O_PATH permits a no-follow handle to a directory with mode 000. The
    // descriptor pins its identity while permissions are repaired through
    // procfs, avoiding glibc's pre-kernel AT_SYMLINK_NOFOLLOW rejection.
    // SAFETY: parent_fd is pinned and name is one terminated entry component.
    let handle_fd = unsafe {
        libc::openat(
            parent_fd,
            name.as_ptr(),
            libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if handle_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new owned descriptor.
    let handle = unsafe { std::fs::File::from_raw_fd(handle_fd) };
    let identity = handle.metadata()?;
    if identity.dev() != observed.st_dev
        || identity.ino() != observed.st_ino
        || identity.uid() != owner
        || !identity.is_dir()
        || identity.dev() != root_device
    {
        return Err(refused("directory removal child identity changed"));
    }
    if identity.mode() & 0o700 != 0o700 {
        let proc_fd = std::ffi::CString::new(format!("/proc/self/fd/{}", handle.as_raw_fd()))
            .map_err(io::Error::other)?;
        // chmod follows this procfs magic link to the object pinned by handle;
        // a replacement of the directory entry cannot redirect the change.
        // SAFETY: proc_fd is NUL-terminated and names the live validated fd.
        if unsafe { libc::chmod(proc_fd.as_ptr(), 0o700) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    let repaired = handle.metadata()?;
    if repaired.dev() != identity.dev()
        || repaired.ino() != identity.ino()
        || repaired.uid() != owner
        || repaired.mode() & 0o700 != 0o700
    {
        return Err(refused("directory removal child identity changed"));
    }

    // Open the traversal descriptor by the retained parent and compare it to
    // the pinned repair handle before recursing. Replacement refuses cleanup.
    // SAFETY: parent is pinned; O_NOFOLLOW and O_DIRECTORY reject replacement
    // symlinks and non-directories.
    let child_fd = unsafe {
        libc::openat(
            parent_fd,
            name.as_ptr(),
            libc::O_RDONLY
                | libc::O_DIRECTORY
                | libc::O_NOFOLLOW
                | libc::O_CLOEXEC
                | libc::O_NONBLOCK,
        )
    };
    if child_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a new owned descriptor.
    let child = unsafe { std::fs::File::from_raw_fd(child_fd) };
    let traversal = child.metadata()?;
    if traversal.dev() != identity.dev()
        || traversal.ino() != identity.ino()
        || traversal.uid() != owner
        || !traversal.is_dir()
    {
        return Err(refused("directory removal child identity changed"));
    }
    Ok(child)
}

#[cfg(unix)]
fn unlink_entry(
    parent_fd: std::os::fd::RawFd,
    name: &std::ffi::CStr,
    directory: bool,
) -> io::Result<()> {
    let flags = if directory { libc::AT_REMOVEDIR } else { 0 };
    // SAFETY: parent descriptor is pinned and name is one terminated entry.
    if unsafe { libc::unlinkat(parent_fd, name.as_ptr(), flags) } == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if !matches!(error.raw_os_error(), Some(libc::EACCES) | Some(libc::EPERM)) {
        return Err(error);
    }
    // The directory is only chmodded after its identity and owner were checked
    // by the caller. This happens once per failed entry, then retries once.
    // SAFETY: fchmod changes permissions on the already-open parent directory.
    if unsafe { libc::fchmod(parent_fd, 0o700) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: same pinned parent and entry; one retry after permission repair.
    if unsafe { libc::unlinkat(parent_fd, name.as_ptr(), flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl Regular {
    /// Create a new owner-only regular leaf without ever opening an existing
    /// path. The caller retains this descriptor for the whole operation and
    /// may later remove it through [`remove_verified`].
    #[cfg(all(test, unix))]
    pub(crate) fn create_exclusive(path: &Path) -> io::Result<Self> {
        Self::open(path, true, true)
    }

    /// Create a leaf beneath an already-retained directory descriptor.  The
    /// caller uses this when the parent was admitted as a private fixture;
    /// reopening the absolute path would reintroduce a pathname race between
    /// parent admission and leaf creation.
    #[cfg(unix)]
    pub(crate) fn create_exclusive_at(parent: &Directory, path: &Path) -> io::Result<Self> {
        use std::ffi::CString;
        use std::os::fd::FromRawFd;
        use std::os::unix::ffi::OsStrExt;
        if path.parent() != Some(parent.path()) {
            return Err(refused(
                "gate file parent does not match retained directory",
            ));
        }
        // Admit and clone the parent before creation. No post-create failure
        // can then leave a leaf without an owned parent descriptor.
        parent.verify()?;
        let retained_parent = parent.try_clone()?;
        let name = CString::new(
            path.file_name()
                .ok_or_else(|| refused("gate file has no name"))?
                .as_bytes(),
        )
        .map_err(io::Error::other)?;
        // SAFETY: parent is retained and name is one terminated component.
        let fd = unsafe {
            libc::openat(
                parent.fd(),
                name.as_ptr(),
                libc::O_RDWR
                    | libc::O_CREAT
                    | libc::O_EXCL
                    | libc::O_NOFOLLOW
                    | libc::O_NONBLOCK
                    | libc::O_CLOEXEC,
                0o600,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // Adopt the descriptor immediately so every post-create error closes
        // it. The retained parent was admitted before openat above.
        let file = unsafe { File::from_raw_fd(fd) };
        let this = Self {
            parent: retained_parent,
            path: path.into(),
            file,
        };
        if let Err(error) = this.verify() {
            return match this.remove_if_same_identity() {
                Ok(()) => Err(error),
                Err(cleanup) => Err(io::Error::other(format!(
                    "created gate leaf verification failed; leaf preserved: {error}; cleanup refused or failed: {cleanup}"
                ))),
            };
        }
        Ok(this)
    }

    pub(crate) fn open_existing(path: &Path) -> io::Result<Self> {
        Self::open(path, false, false)
    }

    /// Remove only this verified regular leaf via its pinned parent. There is
    /// still no atomic lease against an arbitrary same-UID leaf replacement.
    pub(crate) fn remove_verified(self) -> io::Result<()> {
        self.verify()?;
        self.remove_leaf()
    }

    fn remove_leaf(self) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::unix::ffi::OsStrExt;
            let name = CString::new(self.path.file_name().unwrap().as_bytes())
                .map_err(io::Error::other)?;
            // SAFETY: retained parent and one terminated leaf name; no recursion.
            if unsafe { libc::unlinkat(self.parent.fd(), name.as_ptr(), 0) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "verified gate removal is unsupported on this platform",
            ))
        }
    }

    /// Settle a construction error only when both retained identities still
    /// name the objects opened by this instance. A replacement or changed
    /// parent is preserved; this is not a pathname-only cleanup fallback.
    #[cfg(unix)]
    fn remove_if_same_identity(self) -> io::Result<()> {
        let current_parent = std::fs::symlink_metadata(self.parent.path())?;
        if !same_file(
            &self.parent.pins.last().unwrap().1.metadata()?,
            &current_parent,
        ) {
            return Err(refused(
                "gate parent identity changed; preserving created leaf",
            ));
        }
        let current_leaf = std::fs::symlink_metadata(&self.path)?;
        if !same_file(&self.file.metadata()?, &current_leaf)
            || !safe_regular(
                current_leaf.is_file(),
                current_leaf.uid(),
                unsafe { libc::geteuid() },
                current_leaf.nlink(),
                current_leaf.mode(),
            )
        {
            return Err(refused(
                "gate leaf identity changed; preserving replacement",
            ));
        }
        self.remove_leaf()
    }

    #[cfg_attr(not(unix), allow(unused_variables))]
    fn open(path: &Path, create_lock: bool, create_exclusive: bool) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::ffi::CString;
            use std::os::fd::FromRawFd;
            use std::os::unix::ffi::OsStrExt;
            let parent = Directory::open(
                path.parent()
                    .ok_or_else(|| refused("gate file has no parent"))?,
                None,
            )?;
            let name = CString::new(
                path.file_name()
                    .ok_or_else(|| refused("gate file has no name"))?
                    .as_bytes(),
            )
            .map_err(io::Error::other)?;
            let access = if create_lock {
                libc::O_RDWR | libc::O_CREAT
            } else {
                libc::O_RDONLY
            };
            let create = if create_exclusive {
                libc::O_CREAT | libc::O_EXCL
            } else {
                0
            };
            // SAFETY: parent is retained and name is a single terminated component.
            let fd = unsafe {
                libc::openat(
                    parent.fd(),
                    name.as_ptr(),
                    access | create | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                    0o600,
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: descriptor is newly owned here.
            let file = unsafe { File::from_raw_fd(fd) };
            let this = Self {
                parent,
                path: path.into(),
                file,
            };
            this.verify()?;
            Ok(this)
        }
        #[cfg(not(unix))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "verified gate files are unsupported on this platform",
            ))
        }
    }

    pub(crate) fn verify(&self) -> io::Result<()> {
        #[cfg(unix)]
        {
            self.parent.verify()?;
            let meta = self.file.metadata()?;
            // SAFETY: geteuid has no memory arguments.
            if !safe_regular(
                meta.is_file(),
                meta.uid(),
                unsafe { libc::geteuid() },
                meta.nlink(),
                meta.mode(),
            ) || !same_file(&meta, &std::fs::symlink_metadata(&self.path)?)
            {
                return Err(refused("gate file ownership, type or identity changed"));
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "verified gate files are unsupported on this platform",
            ))
        }
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        use std::io::Write;
        self.file.write_all(bytes)
    }

    pub(crate) fn flush(&mut self) -> io::Result<()> {
        use std::io::Write;
        self.file.flush()
    }
}

pub(crate) fn read_regular(path: &Path) -> io::Result<String> {
    use std::io::Read;
    const LIMIT: u64 = 64 * 1024;
    let regular = Regular::open(path, false, false)?;
    if regular.file.metadata()?.len() > LIMIT {
        return Err(refused("gate identity file is oversized"));
    }
    let mut data = Vec::new();
    (&regular.file).take(LIMIT + 1).read_to_end(&mut data)?;
    if data.len() as u64 > LIMIT {
        return Err(refused("gate identity file grew beyond limit"));
    }
    regular.verify()?;
    String::from_utf8(data).map_err(|_| refused("gate identity is not UTF-8"))
}

impl Lock {
    pub(crate) fn acquire(path: &Path) -> io::Result<Self> {
        let regular = Regular::open(path, true, false)?;
        regular.file.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => io::Error::new(
                io::ErrorKind::WouldBlock,
                "gate is already running; retry after it finishes",
            ),
            std::fs::TryLockError::Error(error) => error,
        })?;
        regular.verify()?;
        Ok(Self(regular))
    }
    pub(crate) fn verify(&self) -> io::Result<()> {
        self.0.verify()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::super::owned_test_child::OwnedChild;

    fn private_root() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("thegn-gate-path-")
            .tempdir_in(std::fs::canonicalize(std::env::temp_dir()).unwrap())
            .unwrap()
    }

    #[test]
    fn foreign_owner_and_privilege_sharing_never_admit_regular_files() {
        assert!(safe_regular(true, 1000, 1000, 1, 0o600));
        assert!(!safe_regular(true, 1001, 1000, 1, 0o600));
        assert!(!safe_regular(true, 1000, 1000, 2, 0o600));
        assert!(!safe_regular(true, 1000, 1000, 1, 0o666));
        assert!(!safe_regular(false, 1000, 1000, 1, 0o600));
    }

    #[test]
    fn lock_is_nonblocking_and_releases_with_its_owner() {
        let root = private_root();
        let path = root.path().join("gate.lock");
        let lock = Lock::acquire(&path).unwrap();
        let start = std::time::Instant::now();
        assert!(
            matches!(Lock::acquire(&path), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
        );
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
        drop(lock);
        assert!(Lock::acquire(&path).is_ok());
    }

    #[test]
    fn scratch_directory_is_private_and_detects_path_replacement() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = ScratchDirectory::create("thegn-scratch-test-").unwrap();
        let path = scratch.path().to_path_buf();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        scratch.verify().unwrap();

        let displaced = path.with_extension("owned");
        std::fs::rename(&path, &displaced).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(scratch.verify().is_err());
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&displaced, &path).unwrap();
        scratch.remove_empty().unwrap();
    }

    #[test]
    fn remove_tree_unlinks_without_following_symlinks_and_repairs_read_only_dirs() {
        let root = private_root();
        let tree_path = root.path().join("tree");
        std::fs::create_dir(&tree_path).unwrap();
        std::fs::set_permissions(&tree_path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let tree = Directory::open(&tree_path, Some(&tree_path)).unwrap();
        let nested = tree_path.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let readonly = nested.join("readonly");
        std::fs::create_dir(&readonly).unwrap();
        std::fs::write(readonly.join("payload"), b"owned").unwrap();
        std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o555)).unwrap();
        let target = root.path().join("victim");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("sentinel"), b"keep").unwrap();
        symlink(&target, tree_path.join("link")).unwrap();

        let removal = tree.remove_tree();
        if readonly.exists() {
            std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        removal.unwrap();

        assert!(!tree_path.exists());
        assert_eq!(std::fs::read(target.join("sentinel")).unwrap(), b"keep");
    }

    struct RestoreDirectoryPermissions {
        file: std::fs::File,
        permissions: std::fs::Permissions,
    }

    impl RestoreDirectoryPermissions {
        fn new(path: &Path) -> Self {
            let file = std::fs::File::open(path).unwrap();
            let permissions = file.metadata().unwrap().permissions();
            Self { file, permissions }
        }
    }

    impl Drop for RestoreDirectoryPermissions {
        fn drop(&mut self) {
            if let Err(error) = self.file.set_permissions(self.permissions.clone()) {
                if !std::thread::panicking() {
                    panic!("restore owned removal fixture permissions: {error}");
                }
                std::io::Write::write_fmt(
                    &mut std::io::stderr(),
                    format_args!(
                        "owned removal fixture permission restoration failed during unwind: {error}\n"
                    ),
                )
                .unwrap_or(());
            }
        }
    }

    fn remove_tree_repairs_owned_child_mode(mode: u32) {
        assert_ne!(
            unsafe { libc::geteuid() },
            0,
            "native permission coverage requires an unprivileged runner"
        );
        let root = private_root();
        let tree_path = root.path().join("tree");
        std::fs::create_dir(&tree_path).unwrap();
        std::fs::set_permissions(&tree_path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let tree = Directory::open(&tree_path, Some(&tree_path)).unwrap();
        let nested = tree_path.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let restricted = nested.join("restricted");
        std::fs::create_dir(&restricted).unwrap();
        std::fs::write(restricted.join("payload"), b"remove me").unwrap();
        let restore = RestoreDirectoryPermissions::new(&restricted);
        std::fs::set_permissions(&restricted, std::fs::Permissions::from_mode(mode)).unwrap();

        let sibling = root.path().join("sibling");
        std::fs::create_dir(&sibling).unwrap();
        std::fs::set_permissions(&sibling, std::fs::Permissions::from_mode(0o750)).unwrap();
        std::fs::write(sibling.join("sentinel"), b"keep").unwrap();
        let sibling_mode = std::fs::metadata(&sibling).unwrap().permissions().mode() & 0o777;
        assert_eq!(sibling_mode, 0o750);
        symlink(&sibling, tree_path.join("sibling-link")).unwrap();

        let removal = tree.remove_tree();
        drop(restore);
        removal.unwrap();

        assert!(!tree_path.exists());
        assert_eq!(
            std::fs::metadata(&sibling).unwrap().permissions().mode() & 0o777,
            sibling_mode
        );
        assert_eq!(std::fs::read(sibling.join("sentinel")).unwrap(), b"keep");
    }

    #[test]
    fn remove_tree_repairs_owned_child_mode_0444() {
        remove_tree_repairs_owned_child_mode(0o444);
    }

    #[test]
    fn remove_tree_repairs_owned_child_mode_0000() {
        remove_tree_repairs_owned_child_mode(0o000);
    }

    #[test]
    fn remove_tree_repairs_owned_child_mode_0300() {
        remove_tree_repairs_owned_child_mode(0o300);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn remove_tree_refuses_changed_child_without_repairing_replacement() {
        use std::ffi::CString;

        let root = private_root();
        let tree_path = root.path().join("tree");
        std::fs::create_dir(&tree_path).unwrap();
        std::fs::set_permissions(&tree_path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let tree = Directory::open(&tree_path, Some(&tree_path)).unwrap();
        let child_path = tree_path.join("child");
        std::fs::create_dir(&child_path).unwrap();
        std::fs::set_permissions(&child_path, std::fs::Permissions::from_mode(0o700)).unwrap();

        let child_name = CString::new("child").unwrap();
        // SAFETY: a zeroed libc::stat is a valid writable output buffer.
        let mut observed: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: tree.fd() is retained and child_name is one terminated name.
        assert_eq!(
            unsafe {
                libc::fstatat(
                    tree.fd(),
                    child_name.as_ptr(),
                    &mut observed,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            },
            0
        );

        let displaced = tree_path.join("displaced");
        std::fs::rename(&child_path, &displaced).unwrap();
        std::fs::create_dir(&child_path).unwrap();
        std::fs::set_permissions(&child_path, std::fs::Permissions::from_mode(0o750)).unwrap();
        let replacement_mode = std::fs::metadata(&child_path).unwrap().permissions().mode() & 0o777;

        let result = open_and_repair_child_directory(
            tree.fd(),
            &child_name,
            &observed,
            observed.st_dev as u64,
            // SAFETY: geteuid has no memory arguments.
            unsafe { libc::geteuid() },
        );
        assert!(result.is_err());
        assert_eq!(
            std::fs::metadata(&child_path).unwrap().permissions().mode() & 0o777,
            replacement_mode
        );

        drop(tree);
        std::fs::remove_dir_all(tree_path).unwrap();
    }

    #[test]
    fn remove_tree_rewinds_a_pinned_directory_at_eof() {
        let root = private_root();
        let tree_path = root.path().join("tree");
        std::fs::create_dir(&tree_path).unwrap();
        std::fs::write(tree_path.join("payload"), b"remove").unwrap();
        let tree = Directory::open(&tree_path, Some(&tree_path)).unwrap();

        // fdopendir takes ownership of the duplicate, and reading it to EOF
        // advances the shared directory offset on tree's pinned descriptor.
        // SAFETY: tree.fd() is live; dup returns a new owned descriptor.
        let duplicate = unsafe { libc::dup(tree.fd()) };
        assert!(duplicate >= 0);
        // SAFETY: duplicate is a valid newly owned descriptor.
        let stream = unsafe { libc::fdopendir(duplicate) };
        if stream.is_null() {
            // SAFETY: fdopendir failed, so it did not consume duplicate.
            unsafe { libc::close(duplicate) };
            panic!("fdopendir failed: {}", io::Error::last_os_error());
        }
        let mut entries = 0;
        loop {
            // SAFETY: stream remains live until closedir below.
            if unsafe { libc::readdir(stream) }.is_null() {
                break;
            }
            entries += 1;
        }
        // SAFETY: stream is the unique DIR pointer returned by fdopendir.
        assert_eq!(unsafe { libc::closedir(stream) }, 0);
        assert!(entries >= 3, "directory entries should have been consumed");

        tree.remove_tree().unwrap();
        assert!(!tree_path.exists());
    }

    #[test]
    fn remove_tree_refuses_a_replaced_leaf_and_preserves_the_symlink_target() {
        let root = private_root();
        let path = root.path().join("tree");
        std::fs::create_dir(&path).unwrap();
        let tree = Directory::open(&path, Some(&path)).unwrap();
        let displaced = root.path().join("tree-owned");
        std::fs::rename(&path, &displaced).unwrap();
        let victim = root.path().join("victim");
        std::fs::create_dir(&victim).unwrap();
        std::fs::write(victim.join("sentinel"), b"keep").unwrap();
        symlink(&victim, &path).unwrap();

        assert!(tree.remove_tree().is_err());
        assert!(path.is_symlink());
        assert_eq!(std::fs::read(victim.join("sentinel")).unwrap(), b"keep");
    }

    #[test]
    fn lock_rejects_symlinks_hardlinks_and_replaced_identity() {
        let root = private_root();
        let path = root.path().join("lock");
        let lock = Lock::acquire(&path).unwrap();
        symlink(&path, root.path().join("alias")).unwrap();
        assert!(Lock::acquire(&root.path().join("alias")).is_err());
        std::fs::hard_link(&path, root.path().join("hardlink")).unwrap();
        assert!(lock.verify().is_err());
        assert!(Lock::acquire(&root.path().join("hardlink")).is_err());
        std::fs::rename(&path, root.path().join("previous")).unwrap();
        std::fs::write(&path, b"replacement").unwrap();
        assert!(lock.verify().is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
    }

    #[test]
    fn special_files_and_oversized_identity_fail_without_waiting() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let root = private_root();
        let fifo = root.path().join("fifo");
        let cpath = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: owned private fixture path, valid terminated name.
        assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker_path = fifo.clone();
        let worker = std::thread::spawn(move || {
            sender
                .send((
                    Lock::acquire(&worker_path).is_err(),
                    read_regular(&worker_path).is_err(),
                ))
                .unwrap()
        });
        let result = receiver.recv_timeout(std::time::Duration::from_secs(1));
        // A regressed blocking open is released before joining, so the negative
        // test reports failure rather than leaving an indefinitely stuck worker.
        let unblock = if result.is_err() {
            use std::os::unix::fs::OpenOptionsExt;
            Some(
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&fifo)
                    .unwrap(),
            )
        } else {
            None
        };
        worker.join().unwrap();
        drop(unblock);
        assert_eq!(result.unwrap(), (true, true));
        let socket = root.path().join("socket");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert!(Lock::acquire(&socket).is_err());
        let large = root.path().join("large");
        std::fs::write(&large, vec![b'x'; 64 * 1024 + 1]).unwrap();
        assert!(read_regular(&large).is_err());
    }

    #[test]
    fn directory_rejects_alias_permissions_and_physical_replacement() {
        let root = private_root();
        let path = root.path().join("state");
        let directory = Directory::open(&path, Some(&path)).unwrap();
        symlink(&path, root.path().join("alias")).unwrap();
        assert!(Directory::open(&root.path().join("alias"), None).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(directory.verify().is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::rename(&path, root.path().join("old")).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(directory.verify().is_err());
        assert!(root.path().join("old").is_dir());
        assert!(path.is_dir());
    }

    #[test]
    fn unsafe_directory_error_names_path_owner_and_mode() {
        let root = private_root();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o775)).unwrap();
        let metadata = std::fs::metadata(root.path()).unwrap();
        let requested = root.path().join("gate");

        let error = match Directory::open(&requested, Some(&requested)) {
            Err(error) => error,
            Ok(_) => panic!("unsafe ancestor was admitted"),
        };

        assert!(
            error
                .to_string()
                .contains(&format!("path {:?}", root.path()))
        );
        assert!(error.to_string().contains(&format!(
            "owner uid {}",
            std::os::unix::fs::MetadataExt::uid(&metadata)
        )));
        assert!(error.to_string().contains("mode 775"));
    }

    #[test]
    fn lock_open_failure_is_not_unlocked_success() {
        let root = private_root();
        assert!(Lock::acquire(&root.path().join("missing/lock")).is_err());
        let path = root.path().join("directory");
        std::fs::create_dir(&path).unwrap();
        assert!(Lock::acquire(&path).is_err());
        let file = root.path().join("writable");
        std::fs::write(&file, b"sentinel").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(Lock::acquire(&file).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"sentinel");
    }

    #[test]
    fn exclusive_regular_creation_never_adopts_an_existing_leaf() {
        let root = private_root();
        let path = root.path().join("bundle");
        let mut regular = Regular::create_exclusive(&path).unwrap();
        regular.write_all(b"bundle").unwrap();
        regular.flush().unwrap();
        regular.verify().unwrap();
        assert!(Regular::create_exclusive(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"bundle");
    }

    #[test]
    fn failed_identity_cleanup_preserves_a_replacement() {
        let root = private_root();
        let path = root.path().join("bundle");
        let regular = Regular::create_exclusive(&path).unwrap();
        let retained = root.path().join("retained");
        std::fs::rename(&path, &retained).unwrap();
        std::fs::write(&path, b"foreign replacement").unwrap();
        assert!(regular.remove_if_same_identity().is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"foreign replacement");
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(retained).unwrap();
    }

    #[test]
    #[ignore = "root-owned exact child custody gate"]
    fn exclusive_regular_creation_child() {
        let root = PathBuf::from(std::env::var_os("THEGN_GATE_CHILD_ROOT").unwrap());
        let ready = PathBuf::from(std::env::var_os("THEGN_GATE_CHILD_READY").unwrap());
        let result = PathBuf::from(std::env::var_os("THEGN_GATE_CHILD_RESULT").unwrap());
        let release = root.join("release");
        let target = root.join("shared.bundle");
        File::create_new(&ready).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !release.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(release.exists(), "child barrier release timed out");
        let outcome = match Regular::create_exclusive(&target) {
            Ok(mut file) => {
                file.write_all(b"winner").unwrap();
                file.flush().unwrap();
                "winner"
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => "loser",
            Err(error) => panic!("unexpected exclusive-create error: {error}"),
        };
        std::fs::write(result, outcome).unwrap();
    }

    #[test]
    fn exclusive_regular_creation_has_one_winner_across_two_owned_children() {
        use std::process::{Command, Stdio};
        let root = Arc::new(private_root());
        let root_path = root.path().to_path_buf();
        let release = root_path.join("release");
        let target = root_path.join("shared.bundle");
        let mut children = Vec::new();
        for name in ["a", "b"] {
            let child_dir = root_path.join(format!("child-{name}"));
            std::fs::create_dir(&child_dir).unwrap();
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--ignored",
                    "--exact",
                    "platform::gate_path::tests::exclusive_regular_creation_child",
                    "--nocapture",
                ])
                .env_clear()
                .env("THEGN_GATE_CHILD_ROOT", &root_path)
                .env("THEGN_GATE_CHILD_READY", child_dir.join("ready"))
                .env("THEGN_GATE_CHILD_RESULT", child_dir.join("result"))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            children.push(OwnedChild::spawn(&mut command, Arc::clone(&root)));
        }
        let mut settled = [false, false];
        let deadline = Instant::now() + Duration::from_secs(2);
        while !(root_path.join("child-a/ready").exists()
            && root_path.join("child-b/ready").exists())
            && Instant::now() < deadline
        {
            for (child, done) in children.iter_mut().zip(&mut settled) {
                if !*done {
                    *done = child.poll().is_some();
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            root_path.join("child-a/ready").exists() && root_path.join("child-b/ready").exists()
        );
        File::create_new(&release).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !(root_path.join("child-a/result").exists()
            && root_path.join("child-b/result").exists())
            && Instant::now() < deadline
        {
            for (child, done) in children.iter_mut().zip(&mut settled) {
                if !*done {
                    *done = child.poll().is_some();
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            root_path.join("child-a/result").exists() && root_path.join("child-b/result").exists()
        );
        for (index, child) in children.iter_mut().enumerate() {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !settled[index] && Instant::now() < deadline {
                settled[index] = child.poll().is_some();
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(settled[index], "child did not settle");
        }
        let outcomes = [
            std::fs::read_to_string(root_path.join("child-a/result")).unwrap(),
            std::fs::read_to_string(root_path.join("child-b/result")).unwrap(),
        ];
        assert_eq!(
            outcomes.iter().filter(|v| v.as_str() == "winner").count(),
            1
        );
        assert_eq!(outcomes.iter().filter(|v| v.as_str() == "loser").count(), 1);
        assert_eq!(std::fs::read(&target).unwrap(), b"winner");
        for name in ["a", "b"] {
            let child_dir = root_path.join(format!("child-{name}"));
            std::fs::remove_file(child_dir.join("ready")).unwrap();
            std::fs::remove_file(child_dir.join("result")).unwrap();
            std::fs::remove_dir(child_dir).unwrap();
        }
        std::fs::remove_file(target).unwrap();
        std::fs::remove_file(release).unwrap();
    }
}

#[cfg(all(test, not(unix)))]
mod unsupported_tests {
    use super::*;
    #[test]
    fn unsupported_gate_paths_refuse_without_creation() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state");
        assert!(
            matches!(Directory::open(&path, Some(&path)), Err(error) if error.kind() == io::ErrorKind::Unsupported)
        );
        assert!(
            matches!(Lock::acquire(&path), Err(error) if error.kind() == io::ErrorKind::Unsupported)
        );
        assert!(!path.exists());
    }
}
