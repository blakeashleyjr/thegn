//! Open a regular file beneath a pinned root without following path components.

use std::fs::File;
use std::io;
use std::path::{Component, Path};

static NEXT_SHIM_STAGE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// Per-thread fault injection, so parallel tests do not affect each other.
#[cfg(all(test, target_os = "linux"))]
thread_local! {
    /// Override the probe result for the current thread.
    static FORCE_OPENAT2_PROBE: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
    /// Override the openat2 lookup error for the current thread.
    static FORCE_OPENAT2_LOOKUP: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
    /// Make the procfs reopen fail with `ENOENT`, as without a mounted `/proc`.
    static FORCE_PROC_REOPEN_ENOENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Record that the procfs reopen fallback was reached.
    static PROC_REOPEN_FALLBACK_REACHED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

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
/// refusing symlinks without blocking. When `openat2` is unavailable (pre-5.6
/// kernel or seccomp), Linux uses the same component walk. Remaining platforms
/// fail closed because this module cannot bind a path lookup to the verified
/// directory handle there.
pub(crate) fn open_regular_beneath(root: &Path, rel: &Path) -> io::Result<File> {
    validate_relative(rel)?;
    let root = open_root(root)?;
    open_from_root(&root, rel)
}

/// Whether this platform resolves a root-relative path under a held root
/// descriptor. Where it does not, every beneath-root open fails closed.
#[cfg_attr(not(test), allow(dead_code))] // tests skip unsupported platforms
pub(crate) const BENEATH_RESOLUTION_SUPPORTED: bool = cfg!(target_os = "linux");

/// Return whether a `.git` entry exists in any directory on this root-relative
/// path. The lookup is anchored to the pinned root and refuses ambiguous
/// resolution errors so callers can fail closed.
pub(crate) fn has_nested_git_dir(root: &File, rel: &Path) -> io::Result<bool> {
    validate_relative(rel)?;
    #[cfg(target_os = "linux")]
    {
        let mut parent = std::path::PathBuf::new();
        let parts = rel.components().collect::<Vec<_>>();
        for component in parts.iter().take(parts.len().saturating_sub(1)) {
            parent.push(component.as_os_str());
            let marker = parent.join(".git");
            match open_linux_with(root, &marker, 0) {
                Ok(_) => return Ok(true),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) if error.kind() == io::ErrorKind::InvalidInput => return Ok(true),
                Err(error) => return Err(error),
            }
        }
        Ok(false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _root_metadata = root.metadata()?;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "nested-root lookup unsupported",
        ))
    }
}

/// Open `root` as a directory handle without following a final symlink, for
/// callers that keep the root pinned across many later opens.
pub(crate) fn open_root_dir(root: &Path) -> io::Result<File> {
    open_root(root)
}

/// Open a regular file beneath an already-held root directory handle. With
/// `same_mount`, resolution also refuses to cross a mount point (including a
/// bind mount), so the file stays on the root's filesystem. Where Linux has to
/// use the component walk instead of `openat2`, `same_mount` compares `st_dev`
/// per component, so a bind mount of the same filesystem is not detected there.
pub(crate) fn open_regular_beneath_dir(
    _root: &File,
    rel: &Path,
    _same_mount: bool,
) -> io::Result<File> {
    validate_relative(rel)?;
    #[cfg(target_os = "linux")]
    {
        open_linux_with(_root, rel, if _same_mount { RESOLVE_NO_XDEV } else { 0 })
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "cannot verify root-relative file identity on this platform",
        ))
    }
}

/// Why a beneath-root lookup refused a path, when the refusal is one of the
/// resolution guards rather than a missing or unreadable entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BeneathRefusal {
    /// A symlink or magic link in some component.
    Link,
    /// The lookup would leave the root or cross a mount point.
    CrossesRoot,
}

/// Classify an error from [`open_regular_beneath_dir`].
pub(crate) fn beneath_refusal(_error: &io::Error) -> Option<BeneathRefusal> {
    #[cfg(unix)]
    {
        match _error.raw_os_error() {
            Some(libc::ELOOP) => Some(BeneathRefusal::Link),
            Some(libc::EXDEV) => Some(BeneathRefusal::CrossesRoot),
            _ => None,
        }
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// The metadata that identifies one version of an open file: which inode it
/// is, and the size and change times that move on every content write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileStamp {
    pub(crate) dev: u64,
    pub(crate) ino: u64,
    pub(crate) len: u64,
    pub(crate) mtime_ns: i128,
    pub(crate) ctime_ns: i128,
    pub(crate) nlink: u64,
}

/// Read the [`FileStamp`] of an open file through its descriptor.
pub(crate) fn file_stamp(file: &File) -> io::Result<FileStamp> {
    let metadata = file.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(FileStamp {
            dev: metadata.dev(),
            ino: metadata.ino(),
            len: metadata.len(),
            mtime_ns: i128::from(metadata.mtime()) * 1_000_000_000
                + i128::from(metadata.mtime_nsec()),
            ctime_ns: i128::from(metadata.ctime()) * 1_000_000_000
                + i128::from(metadata.ctime_nsec()),
            nlink: metadata.nlink(),
        })
    }
    #[cfg(not(unix))]
    {
        let mtime_ns = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |duration| duration.as_nanos() as i128);
        Ok(FileStamp {
            dev: 0,
            ino: 0,
            len: metadata.len(),
            mtime_ns,
            ctime_ns: mtime_ns,
            nlink: 1,
        })
    }
}

/// Positional read that leaves the descriptor's cursor alone.
pub(crate) fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_at(buf, offset)
    }
    #[cfg(not(unix))]
    {
        use std::os::windows::fs::FileExt;
        file.seek_read(buf, offset)
    }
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
        open_unix_walk(_root, _rel, false)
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
/// symlink or non-directory in each parent and a non-regular final file. With
/// `same_mount`, also refuse a component whose `st_dev` differs from the root's.
#[cfg(unix)]
fn open_unix_walk(root: &File, rel: &Path, same_mount: bool) -> io::Result<File> {
    use std::os::unix::fs::MetadataExt;
    let root_dev = if same_mount {
        Some(root.metadata()?.dev())
    } else {
        None
    };
    let check_mount = |opened: &File| -> io::Result<()> {
        match root_dev {
            Some(dev) if opened.metadata()?.dev() != dev => {
                Err(io::Error::from_raw_os_error(libc::EXDEV))
            }
            _ => Ok(()),
        }
    };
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
        dir = open_walk_dir(&dir, name)?;
        check_mount(&dir)?;
    }
    #[cfg(target_os = "linux")]
    {
        open_unix_walk_final_linux(&dir, name, root_dev)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let flags =
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC;
        let file = openat_unix(&dir, name, flags, 0)?;
        check_mount(&file)?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        Ok(file)
    }
}

/// `O_PATH | O_NOFOLLOW` opens a final symlink itself instead of failing with
/// `ELOOP`. Report the refusal every other link gets.
#[cfg(target_os = "linux")]
fn refuse_link_handle(handle: &File) -> io::Result<()> {
    if handle.metadata()?.file_type().is_symlink() {
        return Err(io::Error::from_raw_os_error(libc::ELOOP));
    }
    Ok(())
}

/// Open a Linux walk's final component through a verified `O_PATH` handle.
#[cfg(target_os = "linux")]
fn open_unix_walk_final_linux(
    dir: &File,
    name: &std::ffi::OsStr,
    root_dev: Option<u64>,
) -> io::Result<File> {
    use std::os::unix::fs::MetadataExt;
    let path_handle = openat_unix(
        dir,
        name,
        libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        0,
    )?;
    if let Some(dev) = root_dev
        && path_handle.metadata()?.dev() != dev
    {
        return Err(io::Error::from_raw_os_error(libc::EXDEV));
    }
    refuse_link_handle(&path_handle)?;
    if !path_handle.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    match reopen_through_proc(&path_handle) {
        Ok(file) => {
            if let Some(dev) = root_dev
                && file.metadata()?.dev() != dev
            {
                return Err(io::Error::from_raw_os_error(libc::EXDEV));
            }
            Ok(file)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            #[cfg(test)]
            PROC_REOPEN_FALLBACK_REACHED.set(true);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "verified file reopen requires procfs on this platform",
            ))
        }
        Err(error) => Err(error),
    }
}

/// Open the directory `name` in `dir` without following a symlink. Linux checks
/// `O_DIRECTORY` before `O_NOFOLLOW` and reports a symlink as `ENOTDIR`; that
/// case becomes `ELOOP`, so callers see the same refusal as from `openat2`.
#[cfg(unix)]
fn open_walk_dir(dir: &File, name: &std::ffi::OsStr) -> io::Result<File> {
    use std::os::fd::AsRawFd;
    let flags =
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK;
    let error = match openat_unix(dir, name, flags, 0) {
        Err(error) if error.raw_os_error() == Some(libc::ENOTDIR) => error,
        other => return other,
    };
    let name = component_cstring(name)?;
    // SAFETY: `libc::stat` is a plain C struct valid when zeroed.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: the directory descriptor stays open for the call and `name` is
    // one NUL-terminated component.
    let status = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            &mut stat,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if status == 0 && stat.st_mode & libc::S_IFMT == libc::S_IFLNK {
        return Err(io::Error::from_raw_os_error(libc::ELOOP));
    }
    Err(error)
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
    open_linux_with(root, rel, 0)
}

/// The kernel's `struct open_how`.
#[cfg(target_os = "linux")]
#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

/// `RESOLVE_NO_XDEV`: refuse to cross a mount point.
#[cfg(target_os = "linux")]
const RESOLVE_NO_XDEV: u64 = 0x01;

#[cfg(target_os = "linux")]
enum ProbeResult {
    Available,
    Unavailable,
    Error(io::Error),
}

/// Probe this thread's current syscall policy without caching across lookups.
#[cfg(target_os = "linux")]
fn probe_openat2() -> ProbeResult {
    use std::os::fd::FromRawFd;
    #[cfg(test)]
    if let Some(errno) = FORCE_OPENAT2_PROBE.get() {
        return if errno == libc::EINVAL {
            ProbeResult::Available
        } else if errno == libc::ENOSYS {
            ProbeResult::Unavailable
        } else {
            ProbeResult::Error(io::Error::from_raw_os_error(errno))
        };
    }
    let how = OpenHow {
        flags: 0,
        mode: 0,
        resolve: 0,
    };
    // SAFETY: the path is a NUL-terminated literal and `how` outlives the
    // call; the zero size makes the kernel reject the call without a lookup.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            libc::AT_FDCWD,
            c".".as_ptr(),
            &how,
            0usize,
        ) as libc::c_int
    };
    if fd >= 0 {
        // SAFETY: the call returned a new, exclusively owned descriptor.
        drop(unsafe { File::from_raw_fd(fd) });
        return ProbeResult::Available;
    }
    match io::Error::last_os_error().raw_os_error() {
        Some(libc::EINVAL) => ProbeResult::Available,
        Some(libc::ENOSYS) => ProbeResult::Unavailable,
        Some(errno) => ProbeResult::Error(io::Error::from_raw_os_error(errno)),
        None => ProbeResult::Error(io::Error::other("openat2 probe failed without errno")),
    }
}

/// Look up `rel` beneath `root` with one `openat2` call, as an `O_PATH` handle.
#[cfg(target_os = "linux")]
fn openat2_path(root: &File, rel: &Path, extra_resolve: u64) -> io::Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    #[cfg(test)]
    if let Some(errno) = FORCE_OPENAT2_LOOKUP.get() {
        return Err(io::Error::from_raw_os_error(errno));
    }
    let path = std::ffi::CString::new(rel.as_os_str().as_bytes()).map_err(io::Error::other)?;
    let how = OpenHow {
        flags: (libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC) as u64,
        mode: 0,
        // RESOLVE_NO_MAGICLINKS | RESOLVE_NO_SYMLINKS | RESOLVE_BENEATH.
        resolve: 0x02 | 0x04 | 0x08 | extra_resolve,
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
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Reopen an `O_PATH` handle for reading through procfs.
#[cfg(target_os = "linux")]
fn reopen_through_proc(file: &File) -> io::Result<File> {
    use std::os::fd::AsRawFd;
    #[cfg(test)]
    if FORCE_PROC_REOPEN_ENOENT.get() {
        return Err(io::Error::from_raw_os_error(libc::ENOENT));
    }
    File::open(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[cfg(target_os = "linux")]
fn open_linux_with(root: &File, rel: &Path, extra_resolve: u64) -> io::Result<File> {
    let walk = || open_unix_walk(root, rel, extra_resolve & RESOLVE_NO_XDEV != 0);
    let file = match openat2_path(root, rel, extra_resolve) {
        Ok(file) => file,
        Err(error) if error.raw_os_error() == Some(libc::ENOSYS) => return walk(),
        Err(error) if error.raw_os_error() == Some(libc::EPERM) => match probe_openat2() {
            ProbeResult::Available => return Err(error),
            ProbeResult::Unavailable => return walk(),
            ProbeResult::Error(probe_error) => return Err(probe_error),
        },
        Err(error) => return Err(error),
    };
    refuse_link_handle(&file)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let before = file_stamp(&file)?;
    // Reopen the already verified O_PATH inode through procfs. This avoids a
    // second pathname lookup that could race with replacement by a device.
    let data = reopen_through_proc(&file)?;
    if file_stamp(&data)? != before {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "entry changed during open",
        ));
    }
    Ok(data)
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
                if still_ours && let Err(cleanup) = self.remove(stage_name) {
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

    /// Sets a fault-injection hook for this thread and clears it on drop.
    #[cfg(target_os = "linux")]
    struct ForcedBool(&'static std::thread::LocalKey<std::cell::Cell<bool>>);

    #[cfg(target_os = "linux")]
    impl ForcedBool {
        fn new(hook: &'static std::thread::LocalKey<std::cell::Cell<bool>>) -> Self {
            hook.set(true);
            Self(hook)
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for ForcedBool {
        fn drop(&mut self) {
            self.0.set(false);
        }
    }

    #[cfg(target_os = "linux")]
    struct ForcedErrno(&'static std::thread::LocalKey<std::cell::Cell<Option<i32>>>);

    #[cfg(target_os = "linux")]
    impl ForcedErrno {
        fn new(
            hook: &'static std::thread::LocalKey<std::cell::Cell<Option<i32>>>,
            errno: i32,
        ) -> Self {
            hook.set(Some(errno));
            Self(hook)
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for ForcedErrno {
        fn drop(&mut self) {
            self.0.set(None);
        }
    }

    #[cfg(target_os = "linux")]
    fn nested_file_root() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("a/b")).unwrap();
        std::fs::write(root.path().join("a/b/c.txt"), "x").unwrap();
        root
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn enosys_fallback_opens_nested_regular_file() {
        let root = nested_file_root();
        let _forced = ForcedErrno::new(&FORCE_OPENAT2_LOOKUP, libc::ENOSYS);
        let file = open_regular_beneath(root.path(), Path::new("a/b/c.txt")).unwrap();
        assert_eq!(io::read_to_string(file).unwrap(), "x");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lookup_eperm_falls_back_only_when_current_probe_reports_unavailable() {
        let root = nested_file_root();
        let _lookup = ForcedErrno::new(&FORCE_OPENAT2_LOOKUP, libc::EPERM);
        let _probe = ForcedErrno::new(&FORCE_OPENAT2_PROBE, libc::ENOSYS);
        let file = open_regular_beneath(root.path(), Path::new("a/b/c.txt")).unwrap();
        assert_eq!(io::read_to_string(file).unwrap(), "x");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lookup_eperm_is_preserved_when_current_probe_reports_available() {
        let root = nested_file_root();
        let _lookup = ForcedErrno::new(&FORCE_OPENAT2_LOOKUP, libc::EPERM);
        let _probe = ForcedErrno::new(&FORCE_OPENAT2_PROBE, libc::EINVAL);
        let error = open_regular_beneath(root.path(), Path::new("a/b/c.txt")).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EPERM));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lookup_eperm_preserves_unexpected_probe_error() {
        let root = nested_file_root();
        let _lookup = ForcedErrno::new(&FORCE_OPENAT2_LOOKUP, libc::EPERM);
        let _probe = ForcedErrno::new(&FORCE_OPENAT2_PROBE, libc::EIO);
        let error = open_regular_beneath(root.path(), Path::new("a/b/c.txt")).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn enosys_fallback_refuses_symlink_parent_with_eloop() {
        let root = nested_file_root();
        std::os::unix::fs::symlink("a/b", root.path().join("link")).unwrap();
        let _forced = ForcedErrno::new(&FORCE_OPENAT2_LOOKUP, libc::ENOSYS);
        let error = open_regular_beneath(root.path(), Path::new("link/c.txt")).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
        // A regular file as a parent is not a link refusal.
        let error = open_regular_beneath(root.path(), Path::new("a/b/c.txt/d")).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOTDIR));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn enosys_fallback_refuses_symlink_final_with_eloop() {
        let root = nested_file_root();
        std::os::unix::fs::symlink("a/b/c.txt", root.path().join("l")).unwrap();
        let _forced = ForcedErrno::new(&FORCE_OPENAT2_LOOKUP, libc::ENOSYS);
        let error = open_regular_beneath(root.path(), Path::new("l")).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn enosys_fallback_refuses_directory_and_missing() {
        let root = nested_file_root();
        let _forced = ForcedErrno::new(&FORCE_OPENAT2_LOOKUP, libc::ENOSYS);
        let kind = |rel: &str| {
            open_regular_beneath(root.path(), Path::new(rel))
                .unwrap_err()
                .kind()
        };
        assert_eq!(kind("a"), io::ErrorKind::InvalidInput);
        assert_eq!(kind("nope"), io::ErrorKind::NotFound);
        std::os::unix::fs::symlink("/dev/null", root.path().join("device-link")).unwrap();
        // Any final symlink is the same refusal; its target is never opened.
        let error = open_regular_beneath(root.path(), Path::new("device-link")).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ELOOP));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn enosys_fallback_nested_git_dir_detected() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("sub/.git")).unwrap();
        std::fs::create_dir(root.path().join("other")).unwrap();
        let _forced = ForcedErrno::new(&FORCE_OPENAT2_LOOKUP, libc::ENOSYS);
        let dir = open_root_dir(root.path()).unwrap();
        assert!(has_nested_git_dir(&dir, Path::new("sub/file")).unwrap());
        assert!(!has_nested_git_dir(&dir, Path::new("other/file")).unwrap());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_reopen_enoent_fails_closed_and_reaches_fallback() {
        if !Path::new("/proc/self/fd").is_dir() {
            tracing::warn!("skipping: /proc/self/fd prerequisite unavailable");
            return;
        }
        let root = nested_file_root();
        let _lookup = ForcedErrno::new(&FORCE_OPENAT2_LOOKUP, libc::ENOSYS);
        let _forced = ForcedBool::new(&FORCE_PROC_REOPEN_ENOENT);
        PROC_REOPEN_FALLBACK_REACHED.set(false);
        let error = open_regular_beneath(root.path(), Path::new("a/b/c.txt")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert!(PROC_REOPEN_FALLBACK_REACHED.get());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn enosys_fallback_same_mount_ok_on_one_fs() {
        let root = nested_file_root();
        let _forced = ForcedErrno::new(&FORCE_OPENAT2_LOOKUP, libc::ENOSYS);
        let dir = open_root_dir(root.path()).unwrap();
        let file = open_regular_beneath_dir(&dir, Path::new("a/b/c.txt"), true).unwrap();
        assert_eq!(io::read_to_string(file).unwrap(), "x");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn enosys_fallback_same_mount_refuses_another_filesystem() {
        use std::os::unix::fs::MetadataExt;
        // Without a mounted procfs on another device, there is no filesystem to cross into.
        if !Path::new("/proc/version").exists() {
            return;
        }
        let root_metadata = std::fs::metadata("/").unwrap();
        let proc_metadata = std::fs::metadata("/proc/version").unwrap();
        if root_metadata.dev() == proc_metadata.dev() {
            return;
        }
        let _forced = ForcedErrno::new(&FORCE_OPENAT2_LOOKUP, libc::ENOSYS);
        let dir = open_root_dir(Path::new("/")).unwrap();
        let rel = Path::new("proc/version");
        open_regular_beneath_dir(&dir, rel, false).unwrap();
        let error = open_regular_beneath_dir(&dir, rel, true).unwrap_err();
        assert_eq!(beneath_refusal(&error), Some(BeneathRefusal::CrossesRoot));
    }
}
