//! Owner-only file permissions, cross-platform — the "0600 for secrets" seam.
//!
//! Unix is a chmod. Windows has no mode bits; the equivalent is an owner-only
//! DACL, applied through the platform PowerShell ACL API rather than a page of
//! unsafe `SetNamedSecurityInfoW` plumbing. The ACL is rebuilt from an empty,
//! inheritance-protected DACL so pre-existing explicit grants cannot survive.

use std::hash::{BuildHasher, Hash, Hasher};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(test)]
#[cfg_attr(
    not(unix),
    expect(dead_code, reason = "fault points live in the unix branch")
)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PrivateWriteFault {
    Fchmod,
    Write,
    DirSync,
    DirSyncUnsupported,
}

#[cfg(test)]
thread_local! {
    static PRIVATE_WRITE_FAULT: std::cell::Cell<Option<PrivateWriteFault>> = const { std::cell::Cell::new(None) };
    #[cfg(unix)]
    static DIR_SYNCS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    #[cfg(unix)]
    static PUBLISH_STAGE_OBSERVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    #[cfg(unix)]
    static PUBLISH_STAGE_MODE: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

/// Directory fsyncs this thread has issued through private-directory writes
/// and `PrivateDir::sync`; tests reset it with `reset_dir_sync_count`.
#[cfg(all(test, unix))]
pub(crate) fn dir_sync_count() -> u32 {
    DIR_SYNCS.get()
}

#[cfg(all(test, unix))]
pub(crate) fn reset_dir_sync_count() {
    DIR_SYNCS.set(0);
}

#[cfg(test)]
struct PrivateWriteFaultGuard;

#[cfg(test)]
impl Drop for PrivateWriteFaultGuard {
    fn drop(&mut self) {
        PRIVATE_WRITE_FAULT.set(None);
    }
}

#[cfg(test)]
pub(crate) fn with_private_write_fault<T>(fault: PrivateWriteFault, f: impl FnOnce() -> T) -> T {
    PRIVATE_WRITE_FAULT.set(Some(fault));
    let _guard = PrivateWriteFaultGuard;
    f()
}

#[cfg(all(test, unix))]
struct PublishStageObserveGuard;

#[cfg(all(test, unix))]
impl Drop for PublishStageObserveGuard {
    fn drop(&mut self) {
        PUBLISH_STAGE_OBSERVE.set(false);
        PUBLISH_STAGE_MODE.set(None);
    }
}

#[cfg(all(test, unix))]
fn observe_publish_stage_mode<T>(f: impl FnOnce() -> T) -> (T, Option<u32>) {
    PUBLISH_STAGE_OBSERVE.set(true);
    PUBLISH_STAGE_MODE.set(None);
    let _guard = PublishStageObserveGuard;
    let result = f();
    (result, PUBLISH_STAGE_MODE.get())
}

#[cfg(all(test, unix))]
fn take_private_write_fault(expected: PrivateWriteFault) -> bool {
    if PRIVATE_WRITE_FAULT.get() == Some(expected) {
        PRIVATE_WRITE_FAULT.set(None);
        true
    } else {
        false
    }
}

#[cfg(all(test, unix))]
fn inject_fchmod() -> std::io::Result<()> {
    if take_private_write_fault(PrivateWriteFault::Fchmod) {
        Err(std::io::Error::other("injected fault"))
    } else {
        Ok(())
    }
}

#[cfg(all(not(test), unix))]
#[inline(always)]
fn inject_fchmod() -> std::io::Result<()> {
    Ok(())
}

#[cfg(all(test, unix))]
fn inject_write() -> std::io::Result<()> {
    if take_private_write_fault(PrivateWriteFault::Write) {
        Err(std::io::Error::other("injected fault"))
    } else {
        Ok(())
    }
}

#[cfg(all(test, unix))]
fn inject_dir_sync() -> std::io::Result<()> {
    if take_private_write_fault(PrivateWriteFault::DirSync) {
        Err(std::io::Error::other("injected directory sync fault"))
    } else if take_private_write_fault(PrivateWriteFault::DirSyncUnsupported) {
        Err(std::io::Error::from_raw_os_error(nix::libc::EINVAL))
    } else {
        Ok(())
    }
}

#[cfg(all(not(test), unix))]
#[inline(always)]
fn inject_dir_sync() -> std::io::Result<()> {
    Ok(())
}

fn temp_token() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let counter = NEXT.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos());
    let nanos = nanos.unwrap_or(0);
    let mut tokens = [0_u64; 2];
    for (lane, token) in tokens.iter_mut().enumerate() {
        let state = std::collections::hash_map::RandomState::new();
        let mut hasher = state.build_hasher();
        std::process::id().hash(&mut hasher);
        nanos.hash(&mut hasher);
        counter.hash(&mut hasher);
        if lane == 0 {
            0_u8.hash(&mut hasher);
        } else {
            1_u8.hash(&mut hasher);
        }
        *token = hasher.finish();
    }
    format!("{:016x}{:016x}", tokens[0], tokens[1])
}

#[cfg(all(not(test), unix))]
#[inline(always)]
fn inject_write() -> std::io::Result<()> {
    Ok(())
}

/// Create a file or directory symlink using the platform's native API.
/// Callers that use this for optional capabilities can treat `Unsupported` or
/// `PermissionDenied` as an unavailable platform feature.
pub fn create_symlink(_target: &Path, _link: &Path, _is_dir: bool) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(_target, _link)
    }
    #[cfg(windows)]
    {
        if _is_dir {
            std::os::windows::fs::symlink_dir(_target, _link)
        } else {
            std::os::windows::fs::symlink_file(_target, _link)
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "symlinks are unavailable on this platform",
        ))
    }
}

/// True when `mode`'s whole file-format field (`S_IFMT`) equals `kind`. A
/// `contains` test is wrong here: `S_IFSOCK` and `S_IFLNK` include the
/// `S_IFREG` bit and `S_IFBLK` includes the `S_IFDIR` bit.
#[cfg(unix)]
fn mode_is_file_type(mode: nix::sys::stat::mode_t, kind: nix::sys::stat::SFlag) -> bool {
    use nix::sys::stat::SFlag;
    SFlag::from_bits_truncate(mode) & SFlag::S_IFMT == kind
}

/// Open an existing regular file without following its final path component.
///
/// The returned descriptor is checked after opening, so callers can safely
/// read from it without a metadata/open race changing a regular file into a
/// FIFO or device. Unix opens are nonblocking as well as no-follow, preventing
/// a raced FIFO from hanging before that descriptor check.
pub fn open_regular_file_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    open_regular_file(path, true)
}

/// Open or create a private append log without following its final component.
/// Unix opens write-only and nonblocking so write-only files remain usable and
/// a raced FIFO is rejected without waiting for a peer.
pub fn open_log_append(path: &Path) -> std::io::Result<std::fs::File> {
    open_log_append_with(path, true)
}

/// Like [`open_log_append`], but a missing file is `NotFound`, never created.
pub fn open_existing_log_append(path: &Path) -> std::io::Result<std::fs::File> {
    open_log_append_with(path, false)
}

fn open_log_append_with(path: &Path, create: bool) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use nix::fcntl::{OFlag, open};
        use nix::sys::stat::{Mode, SFlag, fchmod, fstat};
        use nix::unistd::geteuid;
        let mut flags = OFlag::O_WRONLY
            | OFlag::O_APPEND
            | OFlag::O_NOFOLLOW
            | OFlag::O_NONBLOCK
            | OFlag::O_CLOEXEC;
        flags.set(OFlag::O_CREAT, create);
        let fd = open(path, flags, Mode::from_bits_truncate(0o600)).map_err(nix_io_error)?;
        let stat = fstat(&fd).map_err(nix_io_error)?;
        if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG
            || stat.st_uid != geteuid().as_raw()
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "log entry is not an owned regular file",
            ));
        }
        if stat.st_mode & 0o7777 != 0o600 {
            fchmod(&fd, Mode::from_bits_truncate(0o600)).map_err(nix_io_error)?;
        }
        Ok(std::fs::File::from(fd))
    }
    #[cfg(not(unix))]
    {
        std::fs::OpenOptions::new()
            .create(create)
            .append(true)
            .open(path)
    }
}

/// Rotate an oversized owned log through a pinned parent directory and only
/// when the active entry still names the descriptor whose size was checked.
pub fn rotate_log_if_over(path: &Path, cap_bytes: u64) -> std::io::Result<bool> {
    rotate_log_if_over_checked(path, cap_bytes, || {})
}

#[cfg(test)]
pub(crate) fn rotate_log_if_over_with_hook(
    path: &Path,
    cap_bytes: u64,
    before_identity_check: impl FnOnce(),
) -> std::io::Result<bool> {
    rotate_log_if_over_checked(path, cap_bytes, before_identity_check)
}

fn rotate_log_if_over_checked(
    path: &Path,
    cap_bytes: u64,
    before_identity_check: impl FnOnce(),
) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        use nix::fcntl::{AtFlags, OFlag, open, openat, renameat};
        #[cfg(not(target_os = "solaris"))]
        use nix::fcntl::{Flock, FlockArg};
        use nix::sys::stat::{Mode, SFlag, fchmod, fstat, fstatat};
        use nix::unistd::geteuid;
        use std::fs::File;
        use std::os::unix::ffi::OsStrExt;
        let parent = match path.parent() {
            Some(parent) if parent.as_os_str().is_empty() => Path::new("."),
            Some(parent) => parent,
            None => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "log path has no parent",
                ));
            }
        };
        let name = path.file_name().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "log path has no name")
        })?;
        let parent_fd = open(
            parent,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(nix_io_error)?;
        let fd = match openat(
            &parent_fd,
            name,
            OFlag::O_WRONLY
                | OFlag::O_APPEND
                | OFlag::O_NONBLOCK
                | OFlag::O_NOFOLLOW
                | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(nix::errno::Errno::EACCES) => openat(
                &parent_fd,
                name,
                OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .map_err(nix_io_error)?,
            Err(error) => return Err(nix_io_error(error)),
        };
        let opened = fstat(&fd).map_err(nix_io_error)?;
        if SFlag::from_bits_truncate(opened.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG
            || opened.st_uid != geteuid().as_raw()
        {
            return Ok(false);
        }
        #[cfg(not(target_os = "solaris"))]
        let locked = Flock::lock(File::from(fd), FlockArg::LockExclusive)
            .map_err(|(_, error)| nix_io_error(error))?;
        #[cfg(not(target_os = "solaris"))]
        let fd = &*locked;
        #[cfg(target_os = "solaris")]
        let file = File::from(fd);
        #[cfg(target_os = "solaris")]
        let fd = &file;
        let stat = fstat(fd).map_err(nix_io_error)?;
        if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG
            || stat.st_uid != geteuid().as_raw()
        {
            return Ok(false);
        }
        if stat.st_size as u64 <= cap_bytes {
            return Ok(false);
        }
        let mut rotated = name.as_bytes().to_vec();
        rotated.extend_from_slice(b".1");
        let rotated = std::ffi::CString::new(rotated).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid log name")
        })?;
        let name = std::ffi::CString::new(name.as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid log name")
        })?;
        before_identity_check();
        let current = fstatat(&parent_fd, name.as_c_str(), AtFlags::AT_SYMLINK_NOFOLLOW)
            .map_err(nix_io_error)?;
        if current.st_dev != stat.st_dev
            || current.st_ino != stat.st_ino
            || current.st_uid != stat.st_uid
        {
            return Ok(false);
        }
        if stat.st_mode & 0o7777 != 0o600 {
            fchmod(fd, Mode::from_bits_truncate(0o600)).map_err(nix_io_error)?;
        }
        // Advisory lock on the checked descriptor serializes competing startup
        // rotators; after acquiring it, recheck the current name above.
        renameat(&parent_fd, name.as_c_str(), &parent_fd, rotated.as_c_str())
            .map_err(nix_io_error)?;
        Ok(true)
    }
    #[cfg(not(unix))]
    {
        let _ = before_identity_check;
        let _ = (path, cap_bytes);
        Ok(false)
    }
}

/// Open a regular file while following a final-component symlink.
pub fn open_regular_file_following(path: &Path) -> std::io::Result<std::fs::File> {
    open_regular_file(path, false)
}

/// Read a small UTF-8 metadata file (for example a Git `.git` pointer or
/// `commondir`) when it is a regular file. Follows a final-component symlink,
/// rejects FIFOs, devices and directories before reading, and refuses content
/// above `max_bytes`.
pub fn read_regular_text_bounded(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    use std::io::Read;

    let file = open_regular_file_following(path)?;
    if file.metadata()?.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{} exceeds the metadata size limit", path.display()),
        ));
    }
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{} exceeds the metadata size limit", path.display()),
        ));
    }
    String::from_utf8(bytes).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{} is not valid UTF-8", path.display()),
        )
    })
}

/// The returned descriptor is checked after opening, so callers can safely read from it without
/// a race changing a regular file into a FIFO or device. Unix opens are nonblocking as well.
fn open_regular_file(path: &Path, nofollow: bool) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use nix::fcntl::{OFlag, open};
        use nix::sys::stat::{Mode, SFlag, fstat};

        let nofollow_flag = if nofollow {
            OFlag::O_NOFOLLOW
        } else {
            OFlag::empty()
        };
        let fd = open(
            path,
            OFlag::O_RDONLY | nofollow_flag | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| {
            // ELOOP is ambiguous for a no-follow open: the leaf may be a
            // symlink, or an intermediate symlink may form a loop.
            if nofollow && error == nix::errno::Errno::ELOOP {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "could not resolve {} without following symlinks",
                        path.display()
                    ),
                )
            } else {
                std::io::Error::from_raw_os_error(error as i32)
            }
        })?;
        let stat = fstat(&fd).map_err(|error| std::io::Error::from_raw_os_error(error as i32))?;
        if !mode_is_file_type(stat.st_mode, SFlag::S_IFREG) {
            let file_type = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
            let kind = if file_type == SFlag::S_IFIFO {
                "FIFO"
            } else if file_type == SFlag::S_IFSOCK {
                "socket"
            } else if file_type == SFlag::S_IFBLK {
                "block device"
            } else if file_type == SFlag::S_IFCHR {
                "character device"
            } else if file_type == SFlag::S_IFDIR {
                "directory"
            } else {
                "non-regular file"
            };
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{} is a {kind}, not a regular file", path.display()),
            ));
        }
        Ok(std::fs::File::from(fd))
    }
    #[cfg(windows)]
    {
        use std::fs::OpenOptions;
        use std::os::windows::fs::OpenOptionsExt;
        let mut options = OpenOptions::new();
        options.read(true);
        if nofollow {
            // Open the reparse point itself so metadata refuses it instead of following it.
            options.custom_flags(
                windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
            );
        }
        let file = options.open(path)?;
        if !file.metadata()?.file_type().is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{} is not a regular file", path.display()),
            ));
        }
        Ok(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, nofollow);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no-follow regular-file opening is unavailable on this platform",
        ))
    }
}

/// Why a user-named secret file was not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretFileError {
    /// The path (final component) does not exist.
    NotFound,
    /// The file exists but must not be used; the text names the path and remedy, never its contents.
    Refused(String),
}

impl std::fmt::Display for SecretFileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => f.write_str("secret file not found"),
            Self::Refused(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for SecretFileError {}

/// Read a `file:` SecretRef after checking its resolved target's owner, mode, link, size and UTF-8.
///
/// Final-component symlinks are followed. Group access is allowed with a one-time warning; world
/// access, non-regular targets, extra links and targets owned by neither the current user nor root
/// are refused. The managed store uses the separate stricter no-follow checks above.
/// The returned string is trimmed; callers treat an empty value as missing.
pub fn read_owner_only_secret_file(path: &Path, max_bytes: u64) -> Result<String, SecretFileError> {
    read_secret_file(path, max_bytes, GroupAccess::Warn)
}

/// Read a host credential from one open handle and refuse all group or world access.
/// The returned string is trimmed; callers validate its format after trimming.
pub fn read_private_secret_file(path: &Path, max_bytes: u64) -> Result<String, SecretFileError> {
    read_secret_file(path, max_bytes, GroupAccess::Refuse)
}

/// Read a systemd service credential from one open handle.
///
/// For a unit with `User=`, systemd keeps the file owned by root with mode `0400` and grants the
/// service user read access through a POSIX ACL. The ACL mask shows up as the group bits, so the
/// mode reads `0440` although no group has access. Group read is therefore accepted; group write
/// or execute and all world access are refused.
/// The returned string is trimmed; callers validate its format after trimming.
pub fn read_service_credential_file(
    path: &Path,
    max_bytes: u64,
) -> Result<String, SecretFileError> {
    read_secret_file(path, max_bytes, GroupAccess::ReadOnly)
}

/// What a secret file's group permission bits may be.
#[derive(Clone, Copy, PartialEq, Eq)]
enum GroupAccess {
    /// Any group bit is refused.
    Refuse,
    /// Group read is accepted silently; group write and execute are refused.
    ReadOnly,
    /// Any group bit is accepted with a one-time warning.
    Warn,
}

fn read_secret_file(
    path: &Path,
    max_bytes: u64,
    group_access: GroupAccess,
) -> Result<String, SecretFileError> {
    let file = open_regular_file_following(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            match std::fs::symlink_metadata(path) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    SecretFileError::Refused(format!(
                        "secret file {} is a dangling symlink; refusing to read it",
                        path.display()
                    ))
                }
                _ => SecretFileError::NotFound,
            }
        } else {
            SecretFileError::Refused(format!("secret file {}: {error}", path.display()))
        }
    })?;
    let metadata = secret_metadata(path, file.metadata())?;
    check_secret_owner(path, owned_by_current_user_or_root(&metadata))?;
    if ensure_single_link_regular_file(&metadata).is_err() {
        return Err(SecretFileError::Refused(format!(
            "secret file {} has other hard links; refusing to read it (remove the extra link, then store the secret again)",
            path.display()
        )));
    }
    if let Some(mode) = mode_bits_from_metadata(&metadata) {
        if mode & 0o007 != 0 {
            return Err(SecretFileError::Refused(format!(
                "secret file {} is world-accessible (mode {mode:o}); refusing to read it (remove world permission bits)",
                path.display()
            )));
        }
        let refused_group_bits = match group_access {
            GroupAccess::Refuse => 0o070,
            GroupAccess::ReadOnly => 0o030,
            GroupAccess::Warn => 0,
        };
        if mode & refused_group_bits != 0 {
            return Err(SecretFileError::Refused(format!(
                "secret file {} is group-accessible (mode {mode:o}); refusing to read it (remove group permission bits)",
                path.display()
            )));
        }
        if group_access == GroupAccess::Warn && mode & 0o070 != 0 {
            warn_group_access_once(path);
        }
    }

    let bytes = read_secret_bytes(file, max_bytes).map_err(|error| {
        SecretFileError::Refused(format!("secret file {}: {error}", path.display()))
    })?;
    if bytes.len() as u64 > max_bytes {
        return Err(SecretFileError::Refused(format!(
            "secret file {} exceeds size limit ({max_bytes} bytes); refusing to read it",
            path.display()
        )));
    }
    String::from_utf8(bytes)
        .map(|value| value.trim().to_string())
        .map_err(|_| {
            SecretFileError::Refused(format!("secret file {} is not valid UTF-8", path.display()))
        })
}

/// Read a worker credential only when the resolved file has exact mode `0600`.
/// Metadata and content are taken from the same open handle to avoid a second
/// path lookup between the permission check and the read.
pub fn read_worker_secret_file(path: &Path, max_bytes: u64) -> Result<String, SecretFileError> {
    let file = open_regular_file_following(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            SecretFileError::NotFound
        } else {
            SecretFileError::Refused(format!("secret file {}: {error}", path.display()))
        }
    })?;
    let metadata = secret_metadata(path, file.metadata())?;
    check_secret_owner(path, owned_by_current_user_or_root(&metadata))?;
    if ensure_single_link_regular_file(&metadata).is_err() {
        return Err(SecretFileError::Refused(format!(
            "secret file {} has other hard links; refusing to read it",
            path.display()
        )));
    }
    if full_mode_bits_from_metadata(&metadata) != Some(0o600) {
        return Err(SecretFileError::Refused(format!(
            "worker credential file {} must have exact mode 600; refusing to read it",
            path.display()
        )));
    }
    let bytes = read_secret_bytes(file, max_bytes).map_err(|error| {
        SecretFileError::Refused(format!("secret file {}: {error}", path.display()))
    })?;
    if bytes.len() as u64 > max_bytes {
        return Err(SecretFileError::Refused(format!(
            "secret file {} exceeds size limit ({max_bytes} bytes); refusing to read it",
            path.display()
        )));
    }
    String::from_utf8(bytes)
        .map(|value| value.trim().to_string())
        .map_err(|_| {
            SecretFileError::Refused(format!("secret file {} is not valid UTF-8", path.display()))
        })
}

fn full_mode_bits_from_metadata(metadata: &std::fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(metadata.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

fn owned_by_current_user_or_root(metadata: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        owner_uid_allowed(metadata.uid(), nix::unistd::geteuid().as_raw())
    }
    #[cfg(not(unix))]
    {
        owned_by_current_user(metadata)
    }
}

fn owner_uid_allowed(owner: u32, effective: u32) -> bool {
    owner == effective || owner == 0
}

fn check_secret_owner(path: &Path, allowed: bool) -> Result<(), SecretFileError> {
    if allowed {
        Ok(())
    } else {
        Err(SecretFileError::Refused(format!(
            "secret file {} is owned by another user; refusing to read it",
            path.display()
        )))
    }
}

fn secret_metadata(
    path: &Path,
    result: std::io::Result<std::fs::Metadata>,
) -> Result<std::fs::Metadata, SecretFileError> {
    result.map_err(|error| {
        SecretFileError::Refused(format!("secret file {}: {error}", path.display()))
    })
}

fn read_secret_bytes(reader: impl std::io::Read, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read;

    let mut bytes = Vec::new();
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn warn_group_access_once(path: &Path) {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};

    static WARNED: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    let warned = WARNED.get_or_init(|| Mutex::new(HashSet::new()));
    let mut paths = warned
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if paths.insert(path.to_path_buf()) {
        tracing::warn!(path = %path.display(), "file secret is group-accessible");
    }
}

/// Restrict a file at `path` to the owning user: `chmod 0600` on unix; on
/// Windows strip inherited ACEs and grant only the current user full control
/// (a protected DACL containing only the current user with full control).
pub fn restrict_to_owner(path: &Path) -> std::io::Result<()> {
    restrict(path, 0o600)
}

/// Restrict a directory at `path` to the owning user (`chmod 0700` on unix —
/// the traverse bit matters; the Windows DACL treatment is identical to files).
pub fn restrict_dir_to_owner(path: &Path) -> std::io::Result<()> {
    restrict(path, 0o700)
}

/// Exclusively create an owner-only directory without replacing an existing
/// path. Unix applies mode 0700 at creation; other platforms apply their
/// owner-only permission mechanism immediately after creation.
pub fn create_owner_only_dir_exclusive(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(path)?;
        restrict_created_dir(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir(path)?;
        restrict_created_dir(path)
    }
}

fn restrict_created_dir(path: &Path) -> std::io::Result<()> {
    if let Err(error) = restrict_dir_to_owner(path) {
        if let Err(cleanup_error) = std::fs::remove_dir(path) {
            tracing::debug!(
                %cleanup_error,
                path = %path.display(),
                "could not remove an insecure temporary directory"
            );
        }
        return Err(error);
    }
    Ok(())
}

/// Make an owner-private file executable (`0o700` on Unix; a no-op where
/// permission bits carry no execute meaning). Keeps platform `#[cfg]` out of
/// call sites.
pub fn make_owner_executable(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(path)?.permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(path, permissions)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Make a test-only helper executable without leaking platform-specific
/// permission code into a provider fixture. Non-Unix test runners skip shell
/// fixtures because their command format is intentionally Unix-only.
#[cfg(any(test, feature = "test-utils"))]
pub fn make_executable_for_test(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(path)?.permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(path, permissions)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Unix shell fixture is unavailable",
        ))
    }
}

#[cfg(any(test, feature = "test-utils"))]
pub fn set_mode_for_test(
    #[cfg(unix)] path: &Path,
    #[cfg(unix)] mode: u32,
    #[cfg(not(unix))] _path: &Path,
    #[cfg(not(unix))] _mode: u32,
) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "file modes are unavailable on this platform",
        ))
    }
}

/// Create a new file without replacement, restrict it to the owning user, and
/// durably write `bytes`. Unix supplies mode 0600 at creation; other platforms
/// apply their owner-only permission mechanism before content is written.
/// Keeping this platform distinction here lets security-sensitive callers stay
/// substrate-agnostic.
pub fn write_owner_only_new(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let _file = write_owner_only_new_handle(path, bytes)?;
    Ok(())
}

fn write_owner_only_new_handle(path: &Path, bytes: &[u8]) -> std::io::Result<std::fs::File> {
    let mut file = create_owner_only_exclusive(path)?;
    let result = file.write_all(bytes).and_then(|()| file.sync_all());
    if let Err(error) = result {
        cleanup_path_if_same(path, file);
        return Err(error);
    }
    Ok(file)
}

/// Exclusively create (never replacing, never following a final-component
/// link) an owner-only file and return the open handle. The primitive behind a
/// git-style `*.lock` file: creation IS the lock acquisition.
pub fn create_owner_only_exclusive(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    let restrict = {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
    };
    #[cfg(not(unix))]
    let restrict = restrict_to_owner(path);
    if let Err(error) = restrict {
        cleanup_path_if_same(path, file);
        return Err(error);
    }
    Ok(file)
}

/// Open or create an owner-only regular lock file without following a
/// final-component symlink. The file is never truncated, and an existing
/// file with wider permissions is tightened on the opened descriptor.
pub fn open_or_create_owner_only_lock(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use nix::fcntl::{OFlag, open};
        use nix::sys::stat::{Mode, SFlag, fchmod, fstat};
        use nix::unistd::geteuid;
        let fd = open(
            path,
            OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::from_bits_truncate(0o600),
        )
        .map_err(nix_io_error)?;
        let stat = fstat(&fd).map_err(nix_io_error)?;
        if !mode_is_file_type(stat.st_mode, SFlag::S_IFREG) || stat.st_uid != geteuid().as_raw() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "lock path is not an owned regular file",
            ));
        }
        if stat.st_mode & 0o777 != 0o600 {
            fchmod(&fd, Mode::from_bits_truncate(0o600)).map_err(nix_io_error)?;
        }
        Ok(std::fs::File::from(fd))
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            // Open a final reparse point itself instead of following it, and
            // deny delete sharing so the verified path cannot be replaced
            // before the DACL is applied to the same object.
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        if !file.metadata()?.file_type().is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "lock path is not a regular file",
            ));
        }
        restrict_to_owner(path)?;
        Ok(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "owner-only lock files are unavailable on this platform",
        ))
    }
}

/// Tighten an existing regular file to owner-only without following a final
/// symlink. Missing paths are ignored; a symlink or non-regular entry is
/// refused rather than chmodded through.
///
/// On Unix the file is never opened. Closing any descriptor of a file drops
/// every POSIX lock the process holds on it, and SQLite keeps such locks on the
/// sidecars this is called for: losing them let another process truncate the
/// shared-memory index while it was mapped here, which is a SIGBUS.
pub fn restrict_existing_regular_to_owner(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use nix::errno::Errno;
        use nix::fcntl::AT_FDCWD;
        use nix::sys::stat::{FchmodatFlags, Mode, SFlag, fchmodat, lstat};
        let stat = match lstat(path) {
            Ok(stat) => stat,
            Err(Errno::ENOENT) => return Ok(()),
            Err(error) => return Err(std::io::Error::from_raw_os_error(error as i32)),
        };
        if !mode_is_file_type(stat.st_mode, SFlag::S_IFREG) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path is not a regular file",
            ));
        }
        let mode = Mode::from_bits_truncate(0o600);
        // A symlink swapped in after the check is still not followed.
        match fchmodat(AT_FDCWD, path, mode, FchmodatFlags::NoFollowSymlink) {
            Ok(()) | Err(Errno::ENOENT) => Ok(()),
            Err(error) => Err(std::io::Error::from_raw_os_error(error as i32)),
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if !file.metadata()?.file_type().is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path is not a regular file",
            ));
        }
        restrict_to_owner(path)?;
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_file() => restrict_to_owner(path),
            Ok(_) => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path is not a regular file",
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// Verify that `path`'s parent directory is owned by the current user and not
/// writable by another local user, so pathname replacement is not possible.
fn ensure_trusted_parent_directory(path: &Path) -> std::io::Result<()> {
    if path.file_name().is_none() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} has no file name", path.display()),
        ));
    }
    let parent = match path.parent() {
        Some(parent) if parent.as_os_str().is_empty() => Path::new("."),
        Some(parent) => parent,
        None => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{} has no parent directory", path.display()),
            ));
        }
    };
    let metadata = std::fs::symlink_metadata(parent)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is not a directory", parent.display()),
        ));
    }
    if !owned_by_current_user(&metadata) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{} is owned by another user", parent.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.mode() & 0o022 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("{} is group or other writable", parent.display()),
            ));
        }
    }
    Ok(())
}

/// Prepare a missing or existing regular file for use as owner-only storage
/// before another component opens it by pathname. A missing file is created
/// exclusively with owner-only permissions before this returns. An existing
/// regular file is verified to be owned by the current user with a single hard
/// link and is restricted to its owner through its opened handle. Symlinks,
/// non-regular files, and files whose parent directory is not trusted are
/// refused without changing any target's permissions.
pub fn prepare_owner_only_regular_file(path: &Path) -> std::io::Result<()> {
    ensure_trusted_parent_directory(path)?;
    match open_verified_owner_only_regular_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match create_owner_only_exclusive(path) {
                Ok(_file) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    open_verified_owner_only_regular_file(path)
                }
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

fn open_verified_owner_only_regular_file(path: &Path) -> std::io::Result<()> {
    let file = open_regular_file_nofollow(path)?;
    let metadata = file.metadata()?;
    if !owned_by_current_user(&metadata) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{} is owned by another user", path.display()),
        ));
    }
    ensure_single_link_regular_file(&metadata)?;
    restrict_open_file_to_owner(&file, path)
}

#[cfg(unix)]
fn restrict_open_file_to_owner(file: &std::fs::File, _path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn restrict_open_file_to_owner(_file: &std::fs::File, path: &Path) -> std::io::Result<()> {
    restrict_to_owner(path)
}

/// Exclusively create an owner-only file while preventing other processes
/// from opening it for reading until the returned handle closes. Windows
/// allows rename sharing but denies read and write sharing during the brief
/// interval in which the inherited DACL is replaced.
pub fn create_owner_only_exclusive_unreadable(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_DELETE;
        let mut options = std::fs::OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .share_mode(FILE_SHARE_DELETE);
        let file = options.open(path)?;
        if let Err(error) = restrict_to_owner(path) {
            return Err(error);
        }
        Ok(file)
    }
    #[cfg(not(windows))]
    {
        create_owner_only_exclusive(path)
    }
}

#[cfg(unix)]
fn cleanup_path_if_same(path: &Path, file: std::fs::File) {
    use std::os::unix::fs::MetadataExt;
    let expected = match file.metadata() {
        Ok(metadata) => (metadata.dev(), metadata.ino()),
        Err(error) => {
            tracing::debug!(%error, path = %path.display(), "unable to identify private temporary for cleanup");
            return;
        }
    };
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if (metadata.dev(), metadata.ino()) == expected => {
            if let Err(error) = std::fs::remove_file(path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::debug!(%error, path = %path.display(), "unable to remove private temporary");
            }
        }
        Ok(_) => {
            tracing::debug!(path = %path.display(), "private temporary changed before cleanup; leaving entry")
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::debug!(%error, path = %path.display(), "unable to inspect private temporary for cleanup")
        }
    }
}

#[cfg(not(unix))]
fn cleanup_path_if_same(path: &Path, file: std::fs::File) {
    drop(file);
    cleanup_path(path);
}

#[cfg(not(unix))]
fn cleanup_path(path: &Path) {
    if let Err(error) = std::fs::remove_file(path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::debug!(%error, path = %path.display(), "unable to remove private temporary");
    }
}

#[cfg(unix)]
fn finish_strict_directory_sync(result: std::io::Result<()>) -> std::io::Result<()> {
    result?;
    #[cfg(test)]
    DIR_SYNCS.set(DIR_SYNCS.get().saturating_add(1));
    Ok(())
}

#[cfg(unix)]
fn finish_directory_sync(result: std::io::Result<()>) -> std::io::Result<()> {
    match result {
        Ok(()) => {
            #[cfg(test)]
            DIR_SYNCS.set(DIR_SYNCS.get().saturating_add(1));
            Ok(())
        }
        Err(error)
            if error.raw_os_error().is_some_and(|code| {
                [nix::libc::EINVAL, nix::libc::ENOTSUP, nix::libc::EOPNOTSUPP].contains(&code)
            }) =>
        {
            tracing::debug!(%error, "filesystem does not support directory sync");
            Ok(())
        }
        Err(error) => Err(error),
    }
}

#[cfg(not(unix))]
fn finish_directory_sync(result: std::io::Result<()>) -> std::io::Result<()> {
    result
}

#[cfg(unix)]
#[allow(
    clippy::unnecessary_cast,
    reason = "stat device and inode fields vary in width across Unix targets"
)]
fn unlink_if_same(dir: &std::os::fd::OwnedFd, name: &str, expected: (u64, u64)) {
    use nix::fcntl::AtFlags;
    use nix::sys::stat::fstatat;
    use nix::unistd::{UnlinkatFlags, unlinkat};
    let inspected = fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW);
    match inspected {
        Ok(stat) if (stat.st_dev as u64, stat.st_ino as u64) == expected => {
            if let Err(error) = unlinkat(dir, name, UnlinkatFlags::NoRemoveDir)
                && error != nix::errno::Errno::ENOENT
            {
                tracing::debug!(%error, name, "unable to remove private temporary");
            }
        }
        Ok(_) => tracing::debug!(
            name,
            "private temporary changed before cleanup; leaving entry"
        ),
        Err(nix::errno::Errno::ENOENT) => {}
        Err(error) => {
            tracing::debug!(%error, name, "unable to inspect private temporary for cleanup")
        }
    }
}

/// Whether `meta` describes a file owned by the current user (always true on
/// platforms without a numeric owner, where the ACL seam applies instead).
pub fn owned_by_current_user(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.uid() == nix::unistd::geteuid().as_raw()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

/// How a daemon-registry endpoint path relates to the current user (THE-246).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointSocket {
    /// Nothing at the path: a stale registry row; connecting proves nobody listens.
    Missing,
    /// A unix socket owned by the effective user.
    Trusted,
    /// Exists but is not a socket (regular file, directory, symlink, fifo).
    NotSocket,
    /// A socket owned by another user.
    ForeignOwner,
    /// The path could not be inspected (permission denied, I/O error).
    Unverifiable,
}

/// Pure decision for an existing path (`symlink_metadata`, so a symlink is `NotSocket`).
pub fn classify_endpoint_socket_kind(
    is_socket: bool,
    owner_uid: u32,
    effective_uid: u32,
) -> EndpointSocket {
    if !is_socket {
        EndpointSocket::NotSocket
    } else if owner_uid != effective_uid {
        EndpointSocket::ForeignOwner
    } else {
        EndpointSocket::Trusted
    }
}

/// Inspect `path` WITHOUT following symlinks. Platforms without a numeric owner return `Trusted` (the ACL seam applies).
pub fn classify_endpoint_socket(path: &std::path::Path) -> EndpointSocket {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        match std::fs::symlink_metadata(path) {
            Ok(meta) => classify_endpoint_socket_kind(
                meta.file_type().is_socket(),
                meta.uid(),
                nix::unistd::geteuid().as_raw(),
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => EndpointSocket::Missing,
            Err(_) => EndpointSocket::Unverifiable,
        }
    }
    #[cfg(not(unix))]
    {
        let _unused = path;
        EndpointSocket::Trusted
    }
}

/// Refuse a regular file that has another hardlink name. Security-sensitive
/// destinations that will be atomically replaced use this as a tamper signal:
/// replacement would not update the contents visible through the other name.
/// This policy is Unix only; other platforms accept regular files.
pub fn ensure_single_link_regular_file(meta: &std::fs::Metadata) -> std::io::Result<()> {
    if !meta.is_file() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() > 1 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "regular file has multiple hardlinks",
            ));
        }
    }
    Ok(())
}

/// Number of additional hard-link names for a regular file. Other file types
/// and platforms without link counts report zero.
pub fn extra_hard_links(meta: &std::fs::Metadata) -> u64 {
    if !meta.is_file() {
        return 0;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.nlink().saturating_sub(1)
    }
    #[cfg(not(unix))]
    {
        0
    }
}

/// Explain that replaced file contents may remain reachable through another
/// hard-link name. The message contains only the path and link count.
pub fn hard_link_residue_note(path: &Path, extra: u64) -> Option<String> {
    (extra > 0).then(|| {
        format!(
            "{} has {extra} other hard link(s); the replaced contents stay readable through that link until it is removed",
            path.display()
        )
    })
}

/// List regular files directly in `dir` that have additional hard-link names.
/// Entry metadata is read without following symlinks.
pub fn hard_linked_files(dir: &Path) -> std::io::Result<Vec<(PathBuf, u64)>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let paths = entries
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    hard_linked_paths(paths, hard_link_entry_extra)
}

fn hard_linked_paths(
    paths: impl IntoIterator<Item = PathBuf>,
    mut entry_extra: impl FnMut(&Path) -> std::io::Result<Option<u64>>,
) -> std::io::Result<Vec<(PathBuf, u64)>> {
    let mut linked = Vec::new();
    for path in paths {
        if let Some(extra) = entry_extra(&path)?
            && extra > 0
        {
            linked.push((path, extra));
        }
    }
    linked.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(linked)
}

/// Extra hard links of one scanned directory entry, read without following
/// symlinks. An entry unlinked between the listing and this read is `None`.
fn hard_link_entry_extra(path: &Path) -> std::io::Result<Option<u64>> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(extra_hard_links(&metadata))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Carry an existing config's permissions to its replacement while limiting
/// the result to owner-only access. This keeps deliberate read-only configs
/// read-only and drops group/other access on Unix.
pub fn preserve_owner_only_permissions(
    source: &std::fs::Metadata,
    destination: &Path,
) -> std::io::Result<()> {
    let mut permissions = std::fs::metadata(destination)?.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        permissions.set_mode(source.mode() & 0o600);
    }
    #[cfg(not(unix))]
    {
        permissions.set_readonly(source.permissions().readonly());
    }
    std::fs::set_permissions(destination, permissions)
}

/// Atomically rename `from` over `to` (replacing it, never following a
/// final-component link in `to`). Windows needs `MoveFileExW`.
pub fn rename_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        replace_file(from, to)
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(from, to)
    }
}

/// Sync the directory entry after an atomic replacement. Windows replacement
/// uses `MOVEFILE_WRITE_THROUGH`; Unix explicitly fsyncs the containing dir.
pub fn sync_parent_dir(_parent: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open(_parent)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        Ok(())
    }
}

/// Spell `path` through its final normal component, dropping a trailing
/// separator or `.` component. `Path::components` already ignores those, but
/// the kernel resolves `link/` and `link/.` through a leaf symlink even with
/// `O_NOFOLLOW`; path-based helpers must pass the bare leaf name instead.
/// Trim the ignored suffix from the original path slice instead of rebuilding
/// it with `parent().join(name)`, which on Windows reparses a drive-relative
/// leaf such as `C:other` as a new prefix and drops the parent.
fn path_without_trailing_separator_or_dot(path: &Path) -> PathBuf {
    path.components().as_path().to_path_buf()
}

/// Make `path` a private (owner-only) real directory, creating it if absent.
///
/// Missing components are created owner-only from the start, so a permissive
/// umask never leaves a newly created directory readable by others even
/// briefly. Refuses a symlink or non-directory at `path` (checked with
/// `symlink_metadata` after creation, so a raced symlink is still caught) and,
/// on Unix, a directory owned by another user. A directory we own is tightened
/// to 0700 (Windows: owner-only DACL). Only `path` itself is vetted: ancestors
/// and later replacement of the directory are out of scope. Use
/// [`ensure_private_dir_beneath`] when the ancestor path can be hostile or
/// replaced concurrently.
pub fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    let inspected = path_without_trailing_separator_or_dot(path);
    let mut missing = Vec::new();
    let mut cursor = inspected.as_path();
    loop {
        match std::fs::symlink_metadata(cursor) {
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                missing.push(cursor);
            }
            Err(error) => return Err(error),
        }
        match cursor.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => cursor = parent,
            _ => break,
        }
    }
    for dir in missing.into_iter().rev() {
        match create_owner_only_dir_exclusive(dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    let meta = std::fs::symlink_metadata(&inspected)?;
    if meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is a symlink, not a directory", path.display()),
        ));
    }
    if !meta.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is not a directory", path.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != nix::unistd::geteuid().as_raw() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("{} is owned by another user", path.display()),
            ));
        }
    }
    restrict_dir_to_owner(&inspected)
}

/// A private directory held open so later operations stay anchored to the
/// directory inode even if one of its ancestors is renamed or replaced.
#[derive(Debug)]
pub struct PrivateDir {
    path: PathBuf,
    #[cfg(unix)]
    fd: std::os::fd::OwnedFd,
}

const PRIVATE_TEMP_PREFIX: &str = ".secret.tmp-";

impl PrivateDir {
    /// Capture the identity of the directory held by this handle.
    pub(crate) fn identity_handle(&self) -> std::io::Result<same_file::Handle> {
        #[cfg(unix)]
        {
            use std::os::fd::AsFd as _;
            same_file::Handle::from_file(std::fs::File::from(self.fd.as_fd().try_clone_to_owned()?))
        }
        #[cfg(not(unix))]
        {
            same_file::Handle::from_path(&self.path)
        }
    }

    /// Return the path used to open this directory. The held handle remains
    /// authoritative if that path is later renamed or replaced.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Restrict this held directory to owner-only access.
    pub fn restrict_to_owner(&self) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use nix::sys::stat::{Mode, fchmod};
            fchmod(&self.fd, Mode::from_bits_truncate(0o700)).map_err(nix_io_error)
        }
        #[cfg(not(unix))]
        {
            restrict_dir_to_owner(&self.path)
        }
    }

    /// Read an existing owner-owned regular child file without following a
    /// symlink, up to `limit` bytes. A missing child is reported as `None`.
    pub fn read_regular(&self, name: &str, limit: u64) -> std::io::Result<Option<Vec<u8>>> {
        let name_path = single_component(name)?;
        #[cfg(unix)]
        let (file, size) = {
            use nix::fcntl::{OFlag, openat};
            use nix::sys::stat::{Mode, SFlag, fstat};
            use nix::unistd::geteuid;

            let fd = match openat(
                &self.fd,
                name_path,
                OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
                Mode::empty(),
            ) {
                Ok(fd) => fd,
                Err(nix::errno::Errno::ENOENT) => return Ok(None),
                Err(nix::errno::Errno::ELOOP) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "private directory entry is a symlink",
                    ));
                }
                Err(error) => return Err(nix_io_error(error)),
            };
            let stat = fstat(&fd).map_err(nix_io_error)?;
            if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "private directory entry is not a regular file",
                ));
            }
            if stat.st_uid != geteuid().as_raw() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "private directory entry is owned by another user",
                ));
            }
            (
                std::fs::File::from(fd),
                u64::try_from(stat.st_size).unwrap_or(0),
            )
        };
        #[cfg(not(unix))]
        let (file, size) = {
            let path = self.path.join(name_path);
            match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "private directory entry is a symlink",
                    ));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error),
            }
            let file = open_regular_file_nofollow(&path)?;
            let metadata = file.metadata()?;
            if !owned_by_current_user(&metadata) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "private directory entry is owned by another user",
                ));
            }
            (file, metadata.len())
        };

        read_bounded(
            file,
            size,
            limit,
            "private directory entry exceeds the read limit",
        )
        .map(Some)
    }

    /// Exclusively create an owner-only file relative to this held directory.
    /// The returned handle is the reservation; an existing entry, including a
    /// symlink, is never replaced.
    pub fn create_owner_only_exclusive(&self, name: &str) -> std::io::Result<std::fs::File> {
        let name_path = single_component(name)?;
        #[cfg(unix)]
        {
            use nix::fcntl::{OFlag, openat};
            use nix::sys::stat::Mode;
            let fd = openat(
                &self.fd,
                name_path,
                OFlag::O_WRONLY
                    | OFlag::O_CREAT
                    | OFlag::O_EXCL
                    | OFlag::O_NOFOLLOW
                    | OFlag::O_CLOEXEC,
                Mode::from_bits_truncate(0o600),
            )
            .map_err(nix_io_error)?;
            Ok(std::fs::File::from(fd))
        }
        #[cfg(not(unix))]
        {
            create_owner_only_exclusive(&self.path.join(name_path))
        }
    }

    /// Create an owner-only temporary file relative to this pinned directory.
    /// The returned name can be passed to [`Self::remove_file`] for cleanup.
    #[cfg(unix)]
    pub fn create_owner_only_temp(&self, bytes: &[u8]) -> std::io::Result<(String, PathBuf)> {
        self.create_owner_only_temp_with_prefix("prompt-", bytes)
    }

    /// Create an owner-only temporary file with a caller-selected filename
    /// prefix beneath this pinned directory.
    #[cfg(unix)]
    pub fn create_owner_only_temp_with_prefix(
        &self,
        prefix: &str,
        bytes: &[u8],
    ) -> std::io::Result<(String, PathBuf)> {
        use nix::fcntl::{OFlag, openat};
        use nix::sys::stat::Mode;

        for _ in 0..8 {
            let name = format!("{prefix}{}", temp_token());
            let name_path = single_component(&name)?;
            let fd = match openat(
                &self.fd,
                name_path,
                OFlag::O_CREAT
                    | OFlag::O_EXCL
                    | OFlag::O_NOFOLLOW
                    | OFlag::O_WRONLY
                    | OFlag::O_CLOEXEC,
                Mode::from_bits_truncate(0o600),
            ) {
                Ok(fd) => fd,
                Err(nix::errno::Errno::EEXIST) => continue,
                Err(error) => return Err(nix_io_error(error)),
            };
            let mut file = std::fs::File::from(fd);
            if let Err(error) = file.write_all(bytes) {
                if let Err(cleanup_error) = self.remove_file(&name) {
                    tracing::debug!(%cleanup_error, "unable to remove incomplete private temporary file");
                }
                return Err(error);
            }
            return Ok((name.clone(), self.path.join(name)));
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate a unique private temporary file",
        ))
    }

    /// Open one regular file without following a leaf symlink, relative to
    /// this held directory handle.
    pub fn open_regular_nofollow(&self, name: &str) -> std::io::Result<std::fs::File> {
        let name_path = single_component(name)?;
        #[cfg(unix)]
        {
            use nix::fcntl::{OFlag, openat};
            use nix::sys::stat::{SFlag, fstat};
            let fd = openat(
                &self.fd,
                name_path,
                OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
                nix::sys::stat::Mode::empty(),
            )
            .map_err(nix_io_error)?;
            let stat = fstat(&fd).map_err(nix_io_error)?;
            if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "private directory entry is not a regular file",
                ));
            }
            Ok(std::fs::File::from(fd))
        }
        #[cfg(not(unix))]
        {
            open_regular_file_nofollow(&self.path.join(name_path))
        }
    }

    /// Open an existing regular child for read and write without following a
    /// leaf symlink, relative to this held directory handle. The file is not
    /// created or truncated.
    #[cfg(unix)]
    pub fn open_regular_nofollow_read_write(&self, name: &str) -> std::io::Result<std::fs::File> {
        let name_path = single_component(name)?;
        use nix::fcntl::{OFlag, openat};
        use nix::sys::stat::{SFlag, fstat};
        let fd = openat(
            &self.fd,
            name_path,
            OFlag::O_RDWR | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
            nix::sys::stat::Mode::empty(),
        )
        .map_err(nix_io_error)?;
        let stat = fstat(&fd).map_err(nix_io_error)?;
        if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "private directory entry is not a regular file",
            ));
        }
        Ok(std::fs::File::from(fd))
    }

    /// Check for an entry without following a leaf symlink.
    pub fn entry_exists_nofollow(&self, name: &str) -> std::io::Result<bool> {
        let name_path = single_component(name)?;
        #[cfg(unix)]
        {
            use nix::fcntl::AtFlags;
            use nix::sys::stat::fstatat;
            match fstatat(&self.fd, name_path, AtFlags::AT_SYMLINK_NOFOLLOW) {
                Ok(_) => Ok(true),
                Err(nix::errno::Errno::ENOENT) => Ok(false),
                Err(error) => Err(nix_io_error(error)),
            }
        }
        #[cfg(not(unix))]
        {
            match std::fs::symlink_metadata(self.path.join(name_path)) {
                Ok(_) => Ok(true),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error),
            }
        }
    }

    /// Check that `name` still refers to the same directory inode held by
    /// `child`, without following a replacement symlink.
    pub fn child_is_same_directory(&self, name: &str, child: &PrivateDir) -> std::io::Result<bool> {
        #[cfg(unix)]
        let name_path = single_component(name)?;
        #[cfg(unix)]
        {
            use nix::fcntl::AtFlags;
            use nix::sys::stat::{SFlag, fstat, fstatat};
            let held = fstat(&child.fd).map_err(nix_io_error)?;
            let named = match fstatat(&self.fd, name_path, AtFlags::AT_SYMLINK_NOFOLLOW) {
                Ok(named) => named,
                Err(nix::errno::Errno::ENOENT) => return Ok(false),
                Err(error) => return Err(nix_io_error(error)),
            };
            Ok(
                SFlag::from_bits_truncate(named.st_mode).contains(SFlag::S_IFDIR)
                    && held.st_dev == named.st_dev
                    && held.st_ino == named.st_ino,
            )
        }
        #[cfg(not(unix))]
        {
            let Some(current) = self.open_child_nofollow(name)? else {
                return Ok(false);
            };
            Ok(current.identity_handle()? == child.identity_handle()?)
        }
    }

    /// Remove one file entry relative to the held directory, without following
    /// links. Returns false if the entry was already absent.
    pub fn remove_file(&self, name: &str) -> std::io::Result<bool> {
        let name_path = single_component(name)?;
        #[cfg(unix)]
        {
            use nix::unistd::{UnlinkatFlags, unlinkat};
            match unlinkat(&self.fd, name_path, UnlinkatFlags::NoRemoveDir) {
                Ok(()) => Ok(true),
                Err(nix::errno::Errno::ENOENT) => Ok(false),
                Err(error) => Err(nix_io_error(error)),
            }
        }
        #[cfg(not(unix))]
        {
            match std::fs::remove_file(self.path.join(name_path)) {
                Ok(()) => Ok(true),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error),
            }
        }
    }

    /// Rename one child over another relative to the held directory handle.
    /// The destination is replaced atomically and no path component is
    /// resolved outside this directory.
    pub fn rename_child(&self, from: &str, to: &str) -> std::io::Result<()> {
        let from_path = single_component(from)?;
        let to_path = single_component(to)?;
        #[cfg(unix)]
        {
            use nix::fcntl::renameat;
            renameat(&self.fd, from_path, &self.fd, to_path).map_err(nix_io_error)
        }
        #[cfg(not(unix))]
        {
            rename_replace(&self.path.join(from_path), &self.path.join(to_path))
        }
    }

    /// Rename one child without replacing an existing destination, relative
    /// to this held directory handle.
    pub fn rename_child_noreplace(&self, from: &str, to: &str) -> std::io::Result<()> {
        let from_path = single_component(from)?;
        let to_path = single_component(to)?;
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        {
            use nix::fcntl::{RenameFlags, renameat2};
            match renameat2(
                &self.fd,
                from_path,
                &self.fd,
                to_path,
                RenameFlags::RENAME_NOREPLACE,
            ) {
                Ok(()) => return Ok(()),
                Err(nix::errno::Errno::EEXIST) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "rename destination already exists",
                    ));
                }
                Err(nix::errno::Errno::EINVAL | nix::errno::Errno::ENOSYS) => {}
                Err(error) => return Err(nix_io_error(error)),
            }
        }
        #[cfg(unix)]
        {
            use nix::fcntl::{AtFlags, renameat};
            use nix::sys::stat::fstatat;
            match fstatat(&self.fd, to_path, AtFlags::AT_SYMLINK_NOFOLLOW) {
                Ok(_) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "rename destination already exists",
                    ));
                }
                Err(nix::errno::Errno::ENOENT) => {}
                Err(error) => return Err(nix_io_error(error)),
            }
            renameat(&self.fd, from_path, &self.fd, to_path).map_err(nix_io_error)
        }
        #[cfg(not(unix))]
        {
            let from_path = self.path.join(from_path);
            let to_path = self.path.join(to_path);
            match std::fs::symlink_metadata(&to_path) {
                Ok(_) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "rename destination already exists",
                    ));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            std::fs::rename(from_path, to_path)
        }
    }

    /// Open an existing child directory relative to this held handle without
    /// following a symlink and without ever creating it. A missing child, a
    /// symlink or a non-directory is `None`. The child must be owned by the
    /// current user and not group/other writable (the same checks
    /// [`ensure_private_dir_beneath`] applies to its walked components).
    pub fn open_child_nofollow(&self, name: &str) -> std::io::Result<Option<PrivateDir>> {
        let name_path = single_component(name)?;
        #[cfg(unix)]
        {
            use nix::fcntl::{OFlag, openat};
            use nix::sys::stat::{Mode, SFlag, fstat};

            let fd = match openat(
                &self.fd,
                name_path,
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            ) {
                Ok(fd) => fd,
                Err(
                    nix::errno::Errno::ENOENT
                    | nix::errno::Errno::ENOTDIR
                    | nix::errno::Errno::ELOOP,
                ) => return Ok(None),
                Err(error) => return Err(nix_io_error(error)),
            };
            let stat = fstat(&fd).map_err(nix_io_error)?;
            // O_DIRECTORY already enforces this; defence in depth.
            if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFDIR {
                return Ok(None);
            }
            check_private_child_dir(stat.st_uid, stat.st_mode & 0o022 != 0)?;
            Ok(Some(PrivateDir {
                path: self.path.join(name_path),
                fd,
            }))
        }
        #[cfg(not(unix))]
        {
            let path = self.path.join(name_path);
            match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => Ok(None),
                Ok(_) => Ok(Some(PrivateDir { path })),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            }
        }
    }

    /// Exclusively create a private child directory relative to this held
    /// directory, then open it without following a replacement symlink.
    pub(crate) fn create_private_child_dir_exclusive(
        &self,
        name: &str,
    ) -> std::io::Result<PrivateDir> {
        let name_path = single_component(name)?;
        #[cfg(unix)]
        {
            use nix::sys::stat::{Mode, mkdirat};
            mkdirat(&self.fd, name_path, Mode::from_bits_truncate(0o700)).map_err(nix_io_error)?;
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir(self.path.join(name_path))?;
            restrict_dir_to_owner(&self.path.join(name_path))?;
        }
        self.open_child_nofollow(name)?.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "new private child directory could not be opened without following links",
            )
        })
    }

    /// Open or create one private child directory relative to this held handle.
    /// A newly created entry is followed by a sync of this directory so its
    /// name is durable before callers publish data beneath it.
    pub fn ensure_private_child_dir(&self, name: &str) -> std::io::Result<PrivateDir> {
        let name_path = single_component(name)?;
        #[cfg(unix)]
        {
            use nix::fcntl::{OFlag, openat};
            use nix::sys::stat::{Mode, SFlag, fstat, mkdirat};
            let fd = match openat(
                &self.fd,
                name_path,
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            ) {
                Ok(fd) => fd,
                Err(nix::errno::Errno::ENOENT) => {
                    match mkdirat(&self.fd, name_path, Mode::from_bits_truncate(0o700)) {
                        Ok(()) => {}
                        Err(nix::errno::Errno::EEXIST) => {}
                        Err(error) => return Err(nix_io_error(error)),
                    }
                    openat(
                        &self.fd,
                        name_path,
                        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                        Mode::empty(),
                    )
                    .map_err(map_directory_open_error)?
                }
                Err(error) => return Err(map_directory_open_error(error)),
            };
            let stat = fstat(&fd).map_err(nix_io_error)?;
            if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFDIR {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "private child entry is not a directory",
                ));
            }
            check_private_child_dir(stat.st_uid, stat.st_mode & 0o022 != 0)?;
            self.sync()?;
            Ok(PrivateDir {
                path: self.path.join(name_path),
                fd,
            })
        }
        #[cfg(not(unix))]
        {
            let path = self.path.join(name_path);
            match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "private child entry is a symlink or not a directory",
                    ));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::create_dir(&path)?;
                    restrict_dir_to_owner(&path)?;
                }
                Err(error) => return Err(error),
            }
            self.sync()?;
            open_private_dir(&path)
        }
    }

    /// Read one entry's metadata relative to this held handle without
    /// following a leaf symlink. A missing entry is `None`.
    ///
    /// On Linux/Android the entry is opened `O_PATH | O_NOFOLLOW` (no read
    /// access, no device side effects) and stat'ed through that fd, so the
    /// answer is pinned to this directory. Other platforms fall back to a
    /// path-based `symlink_metadata`, like the non-unix [`Self::remove_file`].
    pub fn metadata_nofollow(&self, name: &str) -> std::io::Result<Option<std::fs::Metadata>> {
        let name_path = single_component(name)?;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            use nix::fcntl::{OFlag, openat};
            let fd = match openat(
                &self.fd,
                name_path,
                OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                nix::sys::stat::Mode::empty(),
            ) {
                Ok(fd) => fd,
                Err(nix::errno::Errno::ENOENT) => return Ok(None),
                Err(error) => return Err(nix_io_error(error)),
            };
            std::fs::File::from(fd).metadata().map(Some)
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            match std::fs::symlink_metadata(self.path.join(name_path)) {
                Ok(metadata) => Ok(Some(metadata)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            }
        }
    }

    /// Remove one empty child directory relative to the held handle. A
    /// symlink is never followed. Returns false when the child is absent or
    /// not empty; any other failure (including a non-directory) is an error.
    pub fn remove_empty_child_dir(&self, name: &str) -> std::io::Result<bool> {
        let name_path = single_component(name)?;
        #[cfg(unix)]
        {
            use nix::unistd::{UnlinkatFlags, unlinkat};
            match unlinkat(&self.fd, name_path, UnlinkatFlags::RemoveDir) {
                Ok(()) => Ok(true),
                Err(
                    nix::errno::Errno::ENOENT
                    | nix::errno::Errno::ENOTEMPTY
                    | nix::errno::Errno::EEXIST,
                ) => Ok(false),
                Err(error) => Err(nix_io_error(error)),
            }
        }
        #[cfg(not(unix))]
        {
            let path = self.path.join(name_path);
            match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "private directory entry is not a directory",
                    ));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(error),
            }
            match std::fs::remove_dir(&path) {
                Ok(()) => Ok(true),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                    ) =>
                {
                    Ok(false)
                }
                Err(error) => Err(error),
            }
        }
    }

    /// Create or open a lock file beneath this held private directory without
    /// following a leaf symlink. The file is never truncated.
    pub fn open_or_create_regular_nofollow(&self, name: &str) -> std::io::Result<std::fs::File> {
        self.open_or_create_regular_nofollow_mode(name, false)
    }

    /// Create or open an owner-only append file beneath this held private
    /// directory without following a leaf symlink.
    pub fn open_or_create_regular_nofollow_append(
        &self,
        name: &str,
    ) -> std::io::Result<std::fs::File> {
        self.open_or_create_regular_nofollow_mode(name, true)
    }

    fn open_or_create_regular_nofollow_mode(
        &self,
        name: &str,
        append: bool,
    ) -> std::io::Result<std::fs::File> {
        let name_path = single_component(name)?;
        #[cfg(unix)]
        {
            use nix::fcntl::{OFlag, openat};
            use nix::sys::stat::{SFlag, fstat};
            let access = if append {
                OFlag::O_WRONLY
            } else {
                OFlag::O_RDWR
            };
            let mut flags = access | OFlag::O_CREAT | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
            if append {
                flags |= OFlag::O_APPEND | OFlag::O_NONBLOCK;
            }
            // APFS can fail one of two racing O_CREAT opens of the same new
            // name with ENOENT (macOS: two threads creating one lock or log
            // file). The parent stays open and the name is a single
            // component, so ENOENT here is transient; retry it a few times.
            // Sleep rather than yield: on a loaded host the racing creator can
            // be preempted mid-create for longer than a handful of yields.
            let mut enoent_retries: u64 = 0;
            let fd = loop {
                match openat(
                    &self.fd,
                    name_path,
                    flags,
                    nix::sys::stat::Mode::from_bits_truncate(0o600),
                ) {
                    Err(nix::errno::Errno::ENOENT) if enoent_retries < 8 => {
                        enoent_retries += 1;
                        std::thread::sleep(std::time::Duration::from_millis(enoent_retries));
                    }
                    other => break other,
                }
            }
            .map_err(|error| {
                if error == nix::errno::Errno::EISDIR {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "private directory entry is not a regular file",
                    )
                } else {
                    nix_io_error(error)
                }
            })?;
            let stat = fstat(&fd).map_err(nix_io_error)?;
            if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "private directory entry is not a regular file",
                ));
            }
            if stat.st_uid != nix::unistd::geteuid().as_raw() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "private directory entry is owned by another user",
                ));
            }
            if append && stat.st_mode & 0o7777 != 0o600 {
                use nix::sys::stat::{Mode, fchmod};
                fchmod(&fd, Mode::from_bits_truncate(0o600)).map_err(nix_io_error)?;
            }
            Ok(std::fs::File::from(fd))
        }
        #[cfg(not(unix))]
        {
            match std::fs::symlink_metadata(self.path.join(name_path)) {
                Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "private directory entry is not a regular file",
                    ));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .append(append)
                .open(self.path.join(name_path))
        }
    }

    /// List entry names from this pinned directory. Listing errors and entry
    /// iteration errors are returned to the caller.
    pub fn file_names(&self) -> std::io::Result<Vec<std::ffi::OsString>> {
        #[cfg(unix)]
        {
            pinned_directory_entries(&self.fd)?.into_iter().collect()
        }
        #[cfg(not(unix))]
        {
            std::fs::read_dir(&self.path)?
                .map(|entry| entry.map(|entry| entry.file_name()))
                .collect()
        }
    }

    /// Sync directory metadata through the held handle.
    pub fn sync(&self) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            finish_strict_directory_sync(nix::unistd::fsync(&self.fd).map_err(nix_io_error))
        }
        #[cfg(not(unix))]
        {
            sync_parent_dir(&self.path)
        }
    }

    /// Remove stale entries with the requested extension and private temporary
    /// residue while keeping metadata lookup and unlink anchored to this
    /// directory's held handle. The returned count includes removed residue.
    /// Symlinks are always removed, directories and special files are kept,
    /// and regular files are removed only once they reach `max_age`.
    pub fn remove_stale_files(
        &self,
        extension: &str,
        now: std::time::SystemTime,
        max_age: std::time::Duration,
    ) -> usize {
        #[cfg(unix)]
        let entries = pinned_directory_entries(&self.fd).map(|names| names.into_iter());
        #[cfg(not(unix))]
        let entries = std::fs::read_dir(&self.path)
            .map(|entries| entries.map(|entry| entry.map(|entry| entry.file_name())));
        let entries = match entries {
            Ok(entries) => entries,
            Err(error) => {
                tracing::debug!(%error, "unable to list pinned private directory entries");
                return 0;
            }
        };
        let mut removed = 0;
        for entry in entries {
            let name = match entry {
                Ok(name) => name,
                Err(error) => {
                    tracing::debug!(%error, "unable to read private directory entry name");
                    continue;
                }
            };
            let private_residue = name
                .to_str()
                .is_some_and(|name| name.starts_with(PRIVATE_TEMP_PREFIX));
            if !private_residue
                && Path::new(&name)
                    .extension()
                    .and_then(std::ffi::OsStr::to_str)
                    != Some(extension)
            {
                continue;
            }
            #[cfg(unix)]
            let stale = {
                use nix::fcntl::AtFlags;
                use nix::sys::stat::{SFlag, fstatat};

                let stat = match fstatat(&self.fd, Path::new(&name), AtFlags::AT_SYMLINK_NOFOLLOW) {
                    Ok(stat) => stat,
                    Err(error) => {
                        tracing::debug!(%error, "unable to inspect pinned private directory entry");
                        continue;
                    }
                };
                let kind = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
                if kind == SFlag::S_IFLNK {
                    true
                } else if kind != SFlag::S_IFREG || stat.st_mtime < 0 {
                    false
                } else {
                    let modified = std::time::SystemTime::UNIX_EPOCH.checked_add(
                        std::time::Duration::new(stat.st_mtime as u64, stat.st_mtime_nsec as u32),
                    );
                    modified
                        .and_then(|modified| now.duration_since(modified).ok())
                        .is_some_and(|age| age >= max_age)
                }
            };
            #[cfg(not(unix))]
            let stale = {
                let path = self.path.join(&name);
                match std::fs::symlink_metadata(&path) {
                    Ok(metadata) if metadata.file_type().is_symlink() => true,
                    Ok(metadata) if metadata.is_file() => metadata
                        .modified()
                        .ok()
                        .and_then(|modified| now.duration_since(modified).ok())
                        .is_some_and(|age| age >= max_age),
                    Ok(_) => false,
                    Err(error) => {
                        tracing::debug!(%error, "unable to inspect private directory entry");
                        false
                    }
                }
            };
            if stale {
                #[cfg(unix)]
                let result = {
                    use nix::unistd::{UnlinkatFlags, unlinkat};
                    unlinkat(&self.fd, Path::new(&name), UnlinkatFlags::NoRemoveDir)
                        .map_err(nix_io_error)
                };
                #[cfg(not(unix))]
                let result = std::fs::remove_file(self.path.join(&name));
                match result {
                    Ok(()) => removed += 1,
                    Err(error) => {
                        tracing::debug!(%error, "unable to remove stale private directory entry");
                    }
                }
            }
        }
        removed
    }

    /// Atomically publish owner-only bytes under one filename in this
    /// directory. The unpredictable same-directory temporary is file-synced,
    /// published through the held directory descriptor, then directory-synced.
    /// Failure cleanup removes only the object this call created. A directory
    /// sync error is returned after publication, so the new bytes may already
    /// be visible even when this method returns an error. Filesystems that
    /// report directory sync as unsupported are treated as synced.
    pub fn write_owner_only_atomic(&self, name: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
        self.write_owner_only_atomic_with(name, bytes, false)
    }

    /// Like [`Self::write_owner_only_atomic`], but returns unsupported
    /// directory sync errors (`EINVAL`, `ENOTSUP`, `EOPNOTSUPP`) instead of
    /// treating them as success. Custody publishes require the barrier to be
    /// real before remote key mutations.
    pub(crate) fn write_owner_only_atomic_strict(
        &self,
        name: &str,
        bytes: &[u8],
    ) -> std::io::Result<PathBuf> {
        self.write_owner_only_atomic_with(name, bytes, true)
    }

    #[cfg_attr(
        not(unix),
        expect(
            unused_variables,
            reason = "strict directory sync is implemented on Unix only"
        )
    )]
    fn write_owner_only_atomic_with(
        &self,
        name: &str,
        bytes: &[u8],
        strict_directory_sync: bool,
    ) -> std::io::Result<PathBuf> {
        let name_path = single_component(name)?;
        #[cfg(unix)]
        {
            use nix::fcntl::{OFlag, openat, renameat};
            use nix::sys::stat::{Mode, fchmod, fstat};
            let name = name_path;
            let temporary = format!("{PRIVATE_TEMP_PREFIX}{}", temp_token());
            let fd = openat(
                &self.fd,
                temporary.as_str(),
                OFlag::O_CREAT
                    | OFlag::O_EXCL
                    | OFlag::O_NOFOLLOW
                    | OFlag::O_WRONLY
                    | OFlag::O_CLOEXEC,
                Mode::from_bits_truncate(0o600),
            )
            .map_err(nix_io_error)?;
            let stat = fstat(&fd).map_err(nix_io_error)?;
            #[allow(
                clippy::unnecessary_cast,
                reason = "stat device and inode fields vary in width across Unix targets"
            )]
            let expected = (stat.st_dev as u64, stat.st_ino as u64);
            let chmod_result = fchmod(&fd, Mode::from_bits_truncate(0o600))
                .map_err(nix_io_error)
                .and_then(|()| inject_fchmod());
            if let Err(error) = chmod_result {
                unlink_if_same(&self.fd, temporary.as_str(), expected);
                return Err(error);
            }
            let mut file = std::fs::File::from(fd);
            let write_result = file
                .write_all(bytes)
                .and_then(|()| inject_write())
                .and_then(|()| file.sync_all());
            if let Err(error) = write_result {
                unlink_if_same(&self.fd, temporary.as_str(), expected);
                return Err(error);
            }
            use nix::fcntl::AtFlags;
            use nix::sys::stat::{SFlag, fstatat};
            match fstatat(&self.fd, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
                Ok(stat) => {
                    let kind = SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT;
                    if kind == SFlag::S_IFREG && stat.st_nlink > 1 {
                        #[allow(
                            clippy::unnecessary_cast,
                            reason = "st_nlink is u16 on macOS, u64 on Linux"
                        )]
                        let extra = (stat.st_nlink as u64).saturating_sub(1);
                        if let Some(note) = hard_link_residue_note(&self.path.join(name), extra) {
                            tracing::warn!(target: "thegn::fsperm", path = %self.path.join(name).display(), "{note}");
                        }
                    }
                }
                Err(nix::errno::Errno::ENOENT) => {}
                Err(error) => {
                    tracing::debug!(%error, "unable to inspect replaced private file for hard links")
                }
            }
            if let Err(error) = renameat(&self.fd, temporary.as_str(), &self.fd, name) {
                unlink_if_same(&self.fd, temporary.as_str(), expected);
                return Err(nix_io_error(error));
            }
            let sync =
                inject_dir_sync().and_then(|()| nix::unistd::fsync(&self.fd).map_err(nix_io_error));
            if strict_directory_sync {
                finish_strict_directory_sync(sync)?;
            } else {
                finish_directory_sync(sync)?;
            }
            Ok(self.path.join(name))
        }
        #[cfg(not(unix))]
        {
            let path = self.path.join(name_path);
            write_owner_only_atomic(&path, bytes)?;
            Ok(path)
        }
    }
}

/// Read at most `limit` bytes from an opened regular file whose handle reports
/// `size` bytes. A file already larger than `limit` is refused before any byte
/// is read, so an oversized entry never costs a `limit`-sized read and
/// allocation; a file that grows while it is read is still caught by the
/// `limit + 1` bound. The buffer is sized from the handle's length up front with
/// a fallible reservation, so an oversized or unrepresentable length reports an
/// error instead of aborting.
fn read_bounded(
    reader: impl std::io::Read,
    size: u64,
    limit: u64,
    too_large: &'static str,
) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let too_large = || std::io::Error::new(std::io::ErrorKind::InvalidData, too_large);
    if size > limit {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(usize::try_from(size).unwrap_or(usize::MAX))
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::OutOfMemory, "read buffer"))?;
    reader
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(too_large());
    }
    Ok(bytes)
}

fn single_component(name: &str) -> std::io::Result<&Path> {
    single_component_os(std::ffi::OsStr::new(name))
}

fn single_component_os(name: &std::ffi::OsStr) -> std::io::Result<&Path> {
    let path = Path::new(name);
    // `components()` silently drops a trailing separator or `/.`, but the
    // kernel resolves `link/` and `link/.` through a leaf symlink even with
    // O_NOFOLLOW / AT_SYMLINK_NOFOLLOW, so the component must be the whole name.
    if matches!(
        path.components().collect::<Vec<_>>().as_slice(),
        [Component::Normal(component)] if *component == path.as_os_str()
    ) {
        Ok(path)
    } else {
        Err(invalid_private_name())
    }
}

#[cfg(all(test, not(unix)))]
mod private_write_fault_tests {
    use super::{PrivateWriteFault, with_private_write_fault};

    #[test]
    fn fault_helper_is_available_on_non_unix_test_builds() {
        with_private_write_fault(PrivateWriteFault::Write, || ());
    }
}

/// Open an existing owner-only directory without following its leaf symlink.
/// The leaf is pinned by the returned handle; ancestors are trusted.
pub fn open_private_dir(path: &Path) -> std::io::Result<PrivateDir> {
    let opened_path = path_without_trailing_separator_or_dot(path);
    #[cfg(unix)]
    {
        use nix::fcntl::{OFlag, open};
        use nix::sys::stat::{Mode, SFlag, fstat};
        use nix::unistd::geteuid;

        let fd = open(
            opened_path.as_path(),
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(map_directory_open_error)?;
        let stat = fstat(&fd).map_err(nix_io_error)?;
        // O_DIRECTORY already enforces this on supported Unix systems; keep
        // the metadata check as defence in depth if the open flags ever change.
        if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFDIR {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path is not a directory",
            ));
        }
        if stat.st_uid != geteuid().as_raw() || stat.st_mode & 0o077 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "directory is not owned by the current user with owner-only permissions",
            ));
        }
        Ok(PrivateDir {
            path: path.to_path_buf(),
            fd,
        })
    }
    #[cfg(not(unix))]
    {
        let metadata = std::fs::symlink_metadata(&opened_path)?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path is a symlink or not a directory",
            ));
        }
        Ok(PrivateDir {
            path: path.to_path_buf(),
        })
    }
}

/// Open a real directory for configured log destinations without changing or
/// requiring private parent permissions. Child log files remain owner checked.
pub fn open_log_dir(path: &Path) -> std::io::Result<PrivateDir> {
    let opened_path = path_without_trailing_separator_or_dot(path);
    #[cfg(unix)]
    {
        use nix::fcntl::{OFlag, open};
        use nix::sys::stat::{Mode, SFlag, fstat};
        let fd = open(
            opened_path.as_path(),
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(nix_io_error)?;
        let stat = fstat(&fd).map_err(nix_io_error)?;
        if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFDIR {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "log parent is not a directory",
            ));
        }
        Ok(PrivateDir {
            path: path.to_path_buf(),
            fd,
        })
    }
    #[cfg(not(unix))]
    {
        let metadata = std::fs::symlink_metadata(&opened_path)?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "log parent is not a directory",
            ));
        }
        Ok(PrivateDir {
            path: path.to_path_buf(),
        })
    }
}

/// Create and open a private directory by walking `rel` beneath `anchor`.
/// The anchor is trusted and may itself resolve through a symlink; each
/// component below it is opened without following links and remains pinned.
pub fn ensure_private_dir_beneath(anchor: &Path, rel: &Path) -> std::io::Result<PrivateDir> {
    validate_relative_directory(rel)?;
    #[cfg(unix)]
    {
        use nix::fcntl::{OFlag, open, openat};
        use nix::sys::stat::{Mode, SFlag, fchmod, fstat, mkdirat};
        use nix::unistd::geteuid;
        use std::os::fd::OwnedFd;

        let components = rel
            .components()
            .filter_map(|component| match component {
                Component::Normal(name) => Some(name),
                _ => None,
            })
            .collect::<Vec<_>>();
        let mut current: OwnedFd = open(
            anchor,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(nix_io_error)?;
        for (index, name) in components.iter().enumerate() {
            let name_path = Path::new(name);
            let opened = match openat(
                &current,
                name_path,
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            ) {
                Ok(fd) => fd,
                Err(nix::errno::Errno::ENOENT) => {
                    match mkdirat(&current, name_path, Mode::from_bits_truncate(0o700)) {
                        Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
                        Err(error) => return Err(nix_io_error(error)),
                    }
                    openat(
                        &current,
                        name_path,
                        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                        Mode::empty(),
                    )
                    .map_err(map_directory_open_error)?
                }
                Err(error) => return Err(map_directory_open_error(error)),
            };
            let stat = fstat(&opened).map_err(nix_io_error)?;
            if !mode_is_file_type(stat.st_mode, SFlag::S_IFDIR) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("{} is not a directory", name.to_string_lossy()),
                ));
            }
            if stat.st_uid != geteuid().as_raw() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("{} is owned by another user", name.to_string_lossy()),
                ));
            }
            if index + 1 < components.len() && stat.st_mode & 0o022 != 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("{} is group/other writable", name.to_string_lossy()),
                ));
            }
            if index + 1 == components.len() {
                fchmod(&opened, Mode::from_bits_truncate(0o700)).map_err(nix_io_error)?;
            }
            current = opened;
        }
        Ok(PrivateDir {
            path: anchor.join(rel),
            fd: current,
        })
    }
    #[cfg(not(unix))]
    {
        let path = anchor.join(rel);
        ensure_private_dir(&path)?;
        Ok(PrivateDir { path })
    }
}

/// Open an existing directory by walking `rel` beneath `anchor` without
/// creating components or changing their permissions. Missing components are
/// returned as `None`; every existing component is opened without following a
/// symlink.
pub fn open_existing_dir_beneath(anchor: &Path, rel: &Path) -> std::io::Result<Option<PrivateDir>> {
    validate_relative_directory(rel)?;
    #[cfg(unix)]
    {
        use nix::fcntl::{OFlag, open, openat};
        use nix::sys::stat::{Mode, SFlag, fstat};
        use nix::unistd::geteuid;
        use std::os::fd::OwnedFd;

        let components = rel
            .components()
            .filter_map(|component| match component {
                Component::Normal(name) => Some(name),
                _ => None,
            })
            .collect::<Vec<_>>();
        let mut current: OwnedFd = match open(
            anchor,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(nix::errno::Errno::ENOENT) => return Ok(None),
            Err(error) => return Err(nix_io_error(error)),
        };
        for (index, name) in components.iter().enumerate() {
            let name_path = Path::new(name);
            let opened = match openat(
                &current,
                name_path,
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            ) {
                Ok(fd) => fd,
                Err(nix::errno::Errno::ENOENT) => return Ok(None),
                Err(error) => return Err(map_directory_open_error(error)),
            };
            let stat = fstat(&opened).map_err(nix_io_error)?;
            if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFDIR {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("{} is not a directory", name.to_string_lossy()),
                ));
            }
            if stat.st_uid != geteuid().as_raw() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("{} is owned by another user", name.to_string_lossy()),
                ));
            }
            if index + 1 < components.len() && stat.st_mode & 0o022 != 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("{} is group/other writable", name.to_string_lossy()),
                ));
            }
            current = opened;
        }
        Ok(Some(PrivateDir {
            path: anchor.join(rel),
            fd: current,
        }))
    }
    #[cfg(not(unix))]
    {
        let mut path = anchor.to_path_buf();
        for component in rel.components() {
            let Component::Normal(name) = component else {
                continue;
            };
            path.push(name);
            let metadata = match std::fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error),
            };
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "path component is a symlink or not a directory",
                ));
            }
        }
        Ok(Some(PrivateDir { path }))
    }
}

/// A worktree directory held open so child operations remain anchored to its
/// inode if the directory is renamed or its path is replaced.
#[derive(Debug)]
pub struct RootedDir {
    path: PathBuf,
    #[cfg(unix)]
    fd: std::os::fd::OwnedFd,
}

/// Open an existing directory without following its leaf symlink.
pub fn open_rooted_dir(path: &Path) -> std::io::Result<RootedDir> {
    let opened_path = path_without_trailing_separator_or_dot(path);
    #[cfg(unix)]
    {
        use nix::fcntl::{OFlag, open};
        use nix::sys::stat::{Mode, SFlag, fstat};
        use nix::unistd::geteuid;

        let fd = open(
            opened_path.as_path(),
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(map_directory_open_error)?;
        let stat = fstat(&fd).map_err(nix_io_error)?;
        if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFDIR {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path is not a directory",
            ));
        }
        if stat.st_uid != geteuid().as_raw() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "directory is owned by another user",
            ));
        }
        Ok(RootedDir {
            path: path.to_path_buf(),
            fd,
        })
    }
    #[cfg(not(unix))]
    {
        let metadata = std::fs::symlink_metadata(&opened_path)?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path is a symlink or not a directory",
            ));
        }
        Ok(RootedDir {
            path: path.to_path_buf(),
        })
    }
}

/// Open a directory for pinned file publication without requiring the
/// directory itself to be owned by the current user. This is for destinations
/// such as shared temporary directories; individual entries are still checked
/// and staged relative to the held directory handle.
pub fn open_rooted_dir_for_publication(path: &Path) -> std::io::Result<RootedDir> {
    let opened_path = path_without_trailing_separator_or_dot(path);
    #[cfg(unix)]
    {
        use nix::fcntl::{OFlag, open};
        use nix::sys::stat::{Mode, SFlag, fstat};

        let fd = open(
            opened_path.as_path(),
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(map_directory_open_error)?;
        let stat = fstat(&fd).map_err(nix_io_error)?;
        if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFDIR {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path is not a directory",
            ));
        }
        Ok(RootedDir {
            path: path.to_path_buf(),
            fd,
        })
    }
    #[cfg(not(unix))]
    {
        let metadata = std::fs::symlink_metadata(&opened_path)?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path is a symlink or not a directory",
            ));
        }
        Ok(RootedDir {
            path: path.to_path_buf(),
        })
    }
}

impl RootedDir {
    #[cfg(unix)]
    const REMOVE_TREE_MAX_DEPTH: usize = 128;

    /// The path used to open this directory. The handle remains authoritative
    /// if the path is renamed or replaced.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Clone the held directory handle without reopening its path.
    pub fn try_clone(&self) -> std::io::Result<RootedDir> {
        #[cfg(unix)]
        {
            use nix::fcntl::{OFlag, openat};
            use nix::sys::stat::Mode;
            let fd = openat(
                &self.fd,
                ".",
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            )
            .map_err(nix_io_error)?;
            Ok(RootedDir {
                path: self.path.clone(),
                fd,
            })
        }
        #[cfg(not(unix))]
        {
            Ok(RootedDir {
                path: self.path.clone(),
            })
        }
    }

    /// Read one entry's metadata relative to this held handle without
    /// following a leaf symlink. A missing entry is `None`.
    ///
    /// On Linux/Android the entry is opened `O_PATH | O_NOFOLLOW` (no read
    /// access, no device side effects) and stat'ed through that fd, so the
    /// answer is pinned to this directory. Other platforms fall back to a
    /// path-based `symlink_metadata`.
    pub fn metadata_nofollow(&self, name: &str) -> std::io::Result<Option<std::fs::Metadata>> {
        let name_path = single_component(name)?;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            use nix::fcntl::{OFlag, openat};
            let fd = match openat(
                &self.fd,
                name_path,
                OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                nix::sys::stat::Mode::empty(),
            ) {
                Ok(fd) => fd,
                Err(nix::errno::Errno::ENOENT) => return Ok(None),
                Err(error) => return Err(nix_io_error(error)),
            };
            std::fs::File::from(fd).metadata().map(Some)
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            match std::fs::symlink_metadata(self.path.join(name_path)) {
                Ok(metadata) => Ok(Some(metadata)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            }
        }
    }

    /// Open or create one child directory without following a symlink.
    pub fn ensure_child_dir(&self, name: &str) -> std::io::Result<RootedDir> {
        let name_path = single_component(name)?;
        #[cfg(unix)]
        {
            use nix::fcntl::{OFlag, openat};
            use nix::sys::stat::{Mode, SFlag, fstat, mkdirat};

            let fd = match openat(
                &self.fd,
                name_path,
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            ) {
                Ok(fd) => fd,
                Err(nix::errno::Errno::ENOENT) => {
                    match mkdirat(&self.fd, name_path, Mode::from_bits_truncate(0o777)) {
                        Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
                        Err(error) => return Err(nix_io_error(error)),
                    }
                    openat(
                        &self.fd,
                        name_path,
                        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                        Mode::empty(),
                    )
                    .map_err(map_directory_open_error)?
                }
                Err(error) => return Err(map_directory_open_error(error)),
            };
            let stat = fstat(&fd).map_err(nix_io_error)?;
            if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFDIR {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "path component is not a directory",
                ));
            }
            Ok(RootedDir {
                path: self.path.join(name_path),
                fd,
            })
        }
        #[cfg(not(unix))]
        {
            let path = self.path.join(name_path);
            match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "path component is a symlink or not a directory",
                    ))
                }
                Ok(_) => Ok(RootedDir { path }),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::create_dir(&path)?;
                    let metadata = std::fs::symlink_metadata(&path)?;
                    if metadata.file_type().is_symlink() || !metadata.is_dir() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "path component is a symlink or not a directory",
                        ));
                    }
                    Ok(RootedDir { path })
                }
                Err(error) => Err(error),
            }
        }
    }

    /// Atomically replace one regular file relative to this pinned directory.
    #[allow(
        clippy::unnecessary_cast,
        reason = "stat device and inode fields vary in width across Unix targets"
    )]
    pub fn publish_file(&self, name: &str, bytes: &[u8]) -> std::io::Result<()> {
        let name_path = single_component(name)?;
        #[cfg(unix)]
        {
            use nix::fcntl::{AtFlags, OFlag, openat, renameat};
            use nix::sys::stat::{Mode, SFlag, fchmod, fstat, fstatat};
            use nix::unistd::{UnlinkatFlags, unlinkat};

            let existing_mode = match fstatat(&self.fd, name_path, AtFlags::AT_SYMLINK_NOFOLLOW) {
                Ok(stat)
                    if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT
                        == SFlag::S_IFREG =>
                {
                    // Keep only the permission bits. Setuid, setgid and sticky
                    // on the old file must not carry over to bytes received
                    // from a remote provider.
                    Some(stat.st_mode & 0o777)
                }
                Ok(_) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "download destination is not a regular file",
                    ));
                }
                Err(nix::errno::Errno::ENOENT) => None,
                Err(error) => return Err(nix_io_error(error)),
            };

            // Existing destinations stage owner-only from creation so another
            // local user cannot open the temporary file before the preserved
            // mode is applied. New destinations keep the normal umask-based
            // creation mode.
            let creation_mode = match existing_mode {
                Some(_) => 0o600,
                None => 0o666,
            };
            for _ in 0..8 {
                let temporary = format!(".thegn-sync-{}.tmp", temp_token());
                let fd = match openat(
                    &self.fd,
                    temporary.as_str(),
                    OFlag::O_CREAT
                        | OFlag::O_EXCL
                        | OFlag::O_NOFOLLOW
                        | OFlag::O_WRONLY
                        | OFlag::O_CLOEXEC,
                    Mode::from_bits_truncate(creation_mode),
                ) {
                    Ok(fd) => fd,
                    Err(nix::errno::Errno::EEXIST) => continue,
                    Err(error) => return Err(nix_io_error(error)),
                };
                let stat = fstat(&fd).map_err(nix_io_error)?;
                let identity = (stat.st_dev as u64, stat.st_ino as u64);
                let mut file = std::fs::File::from(fd);
                let staged = (|| {
                    #[cfg(all(test, unix))]
                    if PUBLISH_STAGE_OBSERVE.with(|observe| observe.get()) {
                        let staged = fstat(&file).map_err(nix_io_error)?;
                        PUBLISH_STAGE_MODE.set(Some(staged.st_mode as u32 & 0o7777));
                    }
                    file.write_all(bytes)?;
                    if let Some(mode) = existing_mode {
                        fchmod(&file, Mode::from_bits_truncate(mode)).map_err(nix_io_error)?;
                    }
                    Ok(())
                })();
                let result = match staged {
                    Ok(()) => renameat(&self.fd, temporary.as_str(), &self.fd, name_path)
                        .map_err(nix_io_error),
                    Err(error) => Err(error),
                };
                if let Err(error) = result {
                    let cleanup =
                        match fstatat(&self.fd, temporary.as_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
                            Ok(current)
                                if (current.st_dev as u64, current.st_ino as u64) == identity =>
                            {
                                unlinkat(&self.fd, temporary.as_str(), UnlinkatFlags::NoRemoveDir)
                                    .map_err(nix_io_error)
                            }
                            Ok(_) | Err(nix::errno::Errno::ENOENT) => Ok(()),
                            Err(cleanup_error) => Err(nix_io_error(cleanup_error)),
                        };
                    return match cleanup {
                        Ok(()) => Err(error),
                        Err(cleanup_error) => Err(std::io::Error::new(
                            error.kind(),
                            format!("{error}; staging cleanup failed: {cleanup_error}"),
                        )),
                    };
                }
                return Ok(());
            }
            Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "could not allocate a unique download temporary file",
            ))
        }
        #[cfg(not(unix))]
        {
            let path = self.path.join(name_path);
            let existing_permissions = match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "download destination is not a regular file",
                    ));
                }
                Ok(metadata) => Some(metadata.permissions()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error),
            };
            let temporary = self.path.join(format!(".thegn-sync-{}.tmp", temp_token()));
            let result = (|| {
                let mut file = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&temporary)?;
                if let Some(permissions) = existing_permissions {
                    file.set_permissions(permissions)?;
                }
                file.write_all(bytes)?;
                rename_replace(&temporary, &path)
            })();
            if let Err(error) = result {
                match std::fs::remove_file(&temporary) {
                    Ok(()) => return Err(error),
                    Err(cleanup_error) if cleanup_error.kind() == std::io::ErrorKind::NotFound => {
                        return Err(error);
                    }
                    Err(cleanup_error) => {
                        return Err(std::io::Error::new(
                            error.kind(),
                            format!("{error}; staging cleanup failed: {cleanup_error}"),
                        ));
                    }
                }
            }
            Ok(())
        }
    }

    /// Atomically publish one regular file relative to this pinned directory,
    /// applying owner-only permissions before writing its contents.
    #[allow(
        clippy::unnecessary_cast,
        reason = "stat device and inode fields vary in width across Unix targets"
    )]
    pub fn publish_owner_only_file(
        &self,
        name: &std::ffi::OsStr,
        bytes: &[u8],
    ) -> std::io::Result<()> {
        let name_path = single_component_os(name)?;
        #[cfg(unix)]
        {
            use nix::fcntl::{AtFlags, OFlag, openat, renameat};
            use nix::sys::stat::{Mode, SFlag, fchmod, fstatat};
            use nix::unistd::{UnlinkatFlags, unlinkat};

            match fstatat(&self.fd, name_path, AtFlags::AT_SYMLINK_NOFOLLOW) {
                Ok(stat)
                    if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT
                        == SFlag::S_IFREG => {}
                Ok(_) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "destination is not a regular file",
                    ));
                }
                Err(nix::errno::Errno::ENOENT) => {}
                Err(error) => return Err(nix_io_error(error)),
            }

            for _ in 0..8 {
                let temporary = format!(".thegn-private-{}.tmp", temp_token());
                let fd = match openat(
                    &self.fd,
                    temporary.as_str(),
                    OFlag::O_CREAT
                        | OFlag::O_EXCL
                        | OFlag::O_NOFOLLOW
                        | OFlag::O_WRONLY
                        | OFlag::O_CLOEXEC,
                    Mode::from_bits_truncate(0o600),
                ) {
                    Ok(fd) => fd,
                    Err(nix::errno::Errno::EEXIST) => continue,
                    Err(error) => return Err(nix_io_error(error)),
                };
                let mut file = std::fs::File::from(fd);
                use std::os::unix::fs::MetadataExt;
                let stat = file.metadata()?;
                let identity = (stat.dev(), stat.ino());
                let staged = fchmod(&file, Mode::from_bits_truncate(0o600))
                    .map_err(nix_io_error)
                    .and_then(|()| file.write_all(bytes))
                    .and_then(|()| inject_write())
                    .and_then(|()| file.sync_all());
                let result = match staged {
                    Ok(()) => renameat(&self.fd, temporary.as_str(), &self.fd, name_path)
                        .map_err(nix_io_error),
                    Err(error) => Err(error),
                };
                if let Err(error) = result {
                    let cleanup =
                        match fstatat(&self.fd, temporary.as_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
                            Ok(current)
                                if (current.st_dev as u64, current.st_ino as u64) == identity =>
                            {
                                unlinkat(&self.fd, temporary.as_str(), UnlinkatFlags::NoRemoveDir)
                                    .map_err(nix_io_error)
                            }
                            Ok(_) | Err(nix::errno::Errno::ENOENT) => Ok(()),
                            Err(cleanup_error) => Err(nix_io_error(cleanup_error)),
                        };
                    return match cleanup {
                        Ok(()) => Err(error),
                        Err(cleanup_error) => Err(std::io::Error::new(
                            error.kind(),
                            format!("{error}; staging cleanup failed: {cleanup_error}"),
                        )),
                    };
                }
                nix::unistd::fsync(&self.fd).map_err(nix_io_error)?;
                return Ok(());
            }
            Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "could not allocate a unique private temporary file",
            ))
        }
        #[cfg(not(unix))]
        {
            let path = self.path.join(name_path);
            match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "destination is not a regular file",
                    ));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            let temporary = self
                .path
                .join(format!(".thegn-private-{}.tmp", temp_token()));
            let mut file = create_owner_only_exclusive(&temporary)?;
            if let Err(error) = file.write_all(bytes) {
                cleanup_path_if_same(&temporary, file);
                return Err(error);
            }
            if let Err(error) = file.sync_all() {
                cleanup_path_if_same(&temporary, file);
                return Err(error);
            }
            drop(file);
            if let Err(error) = rename_replace(&temporary, &path) {
                cleanup_path(&temporary);
                return Err(error);
            }
            Ok(())
        }
    }

    /// Open an existing child directory without creating it or following a
    /// symlink. A missing child is reported as `None`.
    pub fn open_child_dir(&self, name: &str) -> std::io::Result<Option<RootedDir>> {
        let name_path = single_component(name)?;
        #[cfg(unix)]
        {
            use nix::fcntl::{OFlag, openat};
            use nix::sys::stat::{Mode, SFlag, fstat};

            let fd = match openat(
                &self.fd,
                name_path,
                OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
                Mode::empty(),
            ) {
                Ok(fd) => fd,
                Err(nix::errno::Errno::ENOENT) => return Ok(None),
                Err(error) => return Err(map_directory_open_error(error)),
            };
            let stat = fstat(&fd).map_err(nix_io_error)?;
            if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFDIR {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "path component is not a directory",
                ));
            }
            Ok(Some(RootedDir {
                path: self.path.join(name_path),
                fd,
            }))
        }
        #[cfg(not(unix))]
        {
            let path = self.path.join(name_path);
            match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "path component is a symlink or not a directory",
                    ))
                }
                Ok(_) => Ok(Some(RootedDir { path })),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            }
        }
    }

    /// Read an existing regular child file without following a symlink, up to
    /// `limit` bytes. A missing child is reported as `None`.
    pub fn read_regular(&self, name: &str, limit: u64) -> std::io::Result<Option<Vec<u8>>> {
        self.read_regular_entry(name, limit)
            .map(|entry| entry.map(|(bytes, _)| bytes))
    }

    /// Read an existing regular child and return metadata from the opened file
    /// handle, so mode decisions cannot race a path replacement.
    pub fn read_regular_entry(
        &self,
        name: &str,
        limit: u64,
    ) -> std::io::Result<Option<(Vec<u8>, std::fs::Metadata)>> {
        let name_path = single_component(name)?;
        #[cfg(unix)]
        let mut file = {
            use nix::fcntl::{OFlag, openat};
            use nix::sys::stat::{Mode, SFlag, fstat};

            let fd = match openat(
                &self.fd,
                name_path,
                OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
                Mode::empty(),
            ) {
                Ok(fd) => fd,
                Err(nix::errno::Errno::ENOENT) => return Ok(None),
                Err(nix::errno::Errno::ELOOP) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "local entry is a symlink",
                    ));
                }
                Err(error) => return Err(nix_io_error(error)),
            };
            let stat = fstat(&fd).map_err(nix_io_error)?;
            if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "local entry is not a regular file",
                ));
            }
            std::fs::File::from(fd)
        };
        #[cfg(not(unix))]
        let mut file = {
            let path = self.path.join(name_path);
            let metadata = match std::fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error),
            };
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "local entry is a symlink or not a regular file",
                ));
            }
            std::fs::File::open(path)?
        };
        let metadata = file.metadata()?;
        let bytes = read_bounded(
            &mut file,
            metadata.len(),
            limit,
            "local file exceeds the comparison limit",
        )?;
        if file_metadata_changed(&metadata, &file.metadata()?) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "local file changed while it was being read",
            ));
        }
        Ok(Some((bytes, metadata)))
    }

    /// Read a symlink's exact target bytes relative to this held directory.
    /// The leaf is never followed.
    pub fn read_symlink(&self, name: &str) -> std::io::Result<Option<Vec<u8>>> {
        let name_path = single_component(name)?;
        #[cfg(unix)]
        {
            use nix::fcntl::readlinkat;
            use std::os::unix::ffi::OsStringExt;
            match readlinkat(&self.fd, name_path) {
                Ok(target) => Ok(Some(target.into_vec())),
                Err(nix::errno::Errno::ENOENT) => Ok(None),
                Err(error) => Err(nix_io_error(error)),
            }
        }
        #[cfg(not(unix))]
        {
            match std::fs::read_link(self.path.join(name_path)) {
                Ok(target) => target
                    .to_str()
                    .map(|target| Some(target.as_bytes().to_vec()))
                    .ok_or_else(|| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "symlink target is not representable as UTF-8",
                        )
                    }),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            }
        }
    }

    /// Return whether `path` still names the directory held by this handle.
    /// The final path component is inspected without following a symlink.
    #[allow(
        clippy::unnecessary_cast,
        reason = "stat device and inode fields vary in width across Unix targets"
    )]
    pub fn same_dir_as(&self, path: &Path) -> std::io::Result<bool> {
        #[cfg(unix)]
        {
            use nix::sys::stat::{fstat, lstat};

            let held = fstat(&self.fd).map_err(nix_io_error)?;
            let named = match lstat(path) {
                Ok(stat) => stat,
                Err(nix::errno::Errno::ENOENT) => return Ok(false),
                Err(error) => return Err(nix_io_error(error)),
            };
            Ok(held.st_dev as u64 == named.st_dev as u64
                && held.st_ino as u64 == named.st_ino as u64)
        }
        #[cfg(not(unix))]
        {
            let metadata = match std::fs::symlink_metadata(path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(error),
            };
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Ok(false);
            }
            Ok(std::fs::canonicalize(path)? == std::fs::canonicalize(&self.path)?)
        }
    }

    /// Rename one child over another relative to the held directory handle.
    /// The destination is replaced atomically and no path component is
    /// resolved outside this directory.
    pub fn rename_child(&self, from: &str, to: &str) -> std::io::Result<()> {
        let from_path = single_component(from)?;
        let to_path = single_component(to)?;
        #[cfg(unix)]
        {
            use nix::fcntl::renameat;
            renameat(&self.fd, from_path, &self.fd, to_path).map_err(nix_io_error)
        }
        #[cfg(not(unix))]
        {
            rename_replace(&self.path.join(from_path), &self.path.join(to_path))
        }
    }

    /// Rename one child to another without replacing an existing destination.
    ///
    /// The portable fallback checks that the destination is absent before
    /// renaming, but that check and rename are not atomic.
    pub fn rename_child_noreplace(&self, from: &str, to: &str) -> std::io::Result<()> {
        let from_path = single_component(from)?;
        let to_path = single_component(to)?;
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        {
            use nix::fcntl::{RenameFlags, renameat2};

            match renameat2(
                &self.fd,
                from_path,
                &self.fd,
                to_path,
                RenameFlags::RENAME_NOREPLACE,
            ) {
                Ok(()) => return Ok(()),
                Err(nix::errno::Errno::EEXIST) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "rename destination already exists",
                    ));
                }
                Err(nix::errno::Errno::EINVAL | nix::errno::Errno::ENOSYS) => {}
                Err(error) => return Err(nix_io_error(error)),
            }
        }
        #[cfg(unix)]
        {
            use nix::fcntl::{AtFlags, renameat};
            use nix::sys::stat::fstatat;

            match fstatat(&self.fd, to_path, AtFlags::AT_SYMLINK_NOFOLLOW) {
                Ok(_) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "rename destination already exists",
                    ));
                }
                Err(nix::errno::Errno::ENOENT) => {}
                Err(error) => return Err(nix_io_error(error)),
            }
            renameat(&self.fd, from_path, &self.fd, to_path).map_err(nix_io_error)
        }
        #[cfg(not(unix))]
        {
            let from_path = self.path.join(from_path);
            let to_path = self.path.join(to_path);
            match std::fs::symlink_metadata(&to_path) {
                Ok(_) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "rename destination already exists",
                    ));
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            std::fs::rename(from_path, to_path)
        }
    }

    /// Remove a child tree relative to this held directory handle, without
    /// following symlinks. The handle remains authoritative if its path is
    /// renamed or replaced while removal is in progress.
    pub fn remove_child_tree(&self, name: &str) -> std::io::Result<bool> {
        let name_path = single_component(name)?;
        #[cfg(unix)]
        {
            self.remove_tree_entry(name_path.as_os_str(), 0)
        }
        #[cfg(not(unix))]
        {
            let path = self.path.join(name_path);
            let metadata = match std::fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(error),
            };
            if metadata.is_dir() {
                std::fs::remove_dir_all(path)?;
            } else {
                std::fs::remove_file(path)?;
            }
            Ok(true)
        }
    }

    /// List entry names through the held directory handle.
    #[cfg(unix)]
    fn file_names(&self) -> std::io::Result<Vec<std::ffi::OsString>> {
        pinned_directory_entries(&self.fd)?.into_iter().collect()
    }

    #[cfg(unix)]
    fn remove_tree_entry(&self, name: &std::ffi::OsStr, depth: usize) -> std::io::Result<bool> {
        use nix::fcntl::{AtFlags, OFlag, openat};
        use nix::sys::stat::{Mode, SFlag, fstat, fstatat};
        use nix::unistd::{UnlinkatFlags, geteuid, unlinkat};

        let entry_path = Path::new(name);
        if !matches!(
            entry_path.components().collect::<Vec<_>>().as_slice(),
            [Component::Normal(_)]
        ) {
            return Err(invalid_private_name());
        }
        if depth >= Self::REMOVE_TREE_MAX_DEPTH {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "directory tree too deep to remove",
            ));
        }
        let stat = match fstatat(&self.fd, entry_path, AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(nix::errno::Errno::ENOENT) => return Ok(false),
            Err(error) => return Err(nix_io_error(error)),
        };
        if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFDIR {
            unlinkat(&self.fd, entry_path, UnlinkatFlags::NoRemoveDir).map_err(nix_io_error)?;
            return Ok(true);
        }

        let fd = openat(
            &self.fd,
            entry_path,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(map_directory_open_error)?;
        let opened = fstat(&fd).map_err(nix_io_error)?;
        if SFlag::from_bits_truncate(opened.st_mode) & SFlag::S_IFMT != SFlag::S_IFDIR {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path component is not a directory",
            ));
        }
        if opened.st_uid != geteuid().as_raw() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "directory is owned by another user",
            ));
        }
        let child = RootedDir {
            path: self.path.join(entry_path),
            fd,
        };
        for entry in child.file_names()? {
            child.remove_tree_entry(&entry, depth + 1)?;
        }
        unlinkat(&self.fd, entry_path, UnlinkatFlags::RemoveDir).map_err(nix_io_error)?;
        Ok(true)
    }
}

fn invalid_private_name() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "name must be a single normal path component",
    )
}

fn validate_relative_directory(rel: &Path) -> std::io::Result<()> {
    let components = rel.components().collect::<Vec<_>>();
    if components.is_empty()
        || components
            .iter()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "relative directory must contain only normal path components",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn nix_io_error(error: nix::errno::Errno) -> std::io::Error {
    std::io::Error::from_raw_os_error(error as i32)
}

/// List names through a fresh directory stream opened relative to a pinned
/// descriptor. Opening `.` creates an independent read position for each
/// listing, while `fdopendir` avoids the platform-specific `/dev/fd` path
/// boundary (which is not a directory on Darwin).
#[cfg(unix)]
fn pinned_directory_entries(
    directory: &impl std::os::fd::AsFd,
) -> std::io::Result<Vec<std::io::Result<std::ffi::OsString>>> {
    use nix::fcntl::{OFlag, openat};
    use nix::sys::stat::Mode;

    let fd = openat(
        std::os::fd::AsFd::as_fd(directory),
        ".",
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(nix_io_error)?;
    let mut stream = OwnedDirectoryStream::from_fd(fd)?;
    let mut entries = Vec::new();
    loop {
        match stream.next_name() {
            Ok(Some(name))
                if name != std::ffi::OsStr::new(".") && name != std::ffi::OsStr::new("..") =>
            {
                entries.push(Ok(name));
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(error) => {
                entries.push(Err(error));
                break;
            }
        }
    }
    Ok(entries)
}

/// An owned `fdopendir` stream. The `OwnedFd` stays live until `fdopendir`
/// succeeds, so a failed conversion closes it when the local value drops.
#[cfg(unix)]
struct OwnedDirectoryStream(std::ptr::NonNull<nix::libc::DIR>);

#[cfg(unix)]
impl OwnedDirectoryStream {
    fn from_fd(fd: std::os::fd::OwnedFd) -> std::io::Result<Self> {
        use std::os::fd::{AsRawFd, IntoRawFd};

        // SAFETY: `fd` is an owned, open descriptor. POSIX `fdopendir` takes
        // ownership only on success; on failure `fd` remains owned here and
        // is closed by its `OwnedFd` drop.
        let raw_stream = unsafe { nix::libc::fdopendir(fd.as_raw_fd()) };
        let Some(stream) = std::ptr::NonNull::new(raw_stream) else {
            return Err(std::io::Error::last_os_error());
        };
        // `fdopendir` owns the descriptor now. Prevent `OwnedFd` from closing
        // it; `closedir` below owns its eventual close.
        let _ = fd.into_raw_fd();
        Ok(Self(stream))
    }

    fn next_name(&mut self) -> std::io::Result<Option<std::ffi::OsString>> {
        use std::os::unix::ffi::OsStringExt;

        nix::errno::Errno::clear();
        // SAFETY: the stream remains live for `self`; `readdir` returns either
        // null or a pointer to an entry valid until the next call on this
        // stream. The name is copied before that next call.
        let entry = unsafe { nix::libc::readdir(self.0.as_ptr()) };
        if entry.is_null() {
            let error = nix::errno::Errno::last_raw();
            return if error == 0 {
                Ok(None)
            } else {
                Err(std::io::Error::from_raw_os_error(error))
            };
        }

        // SAFETY: `readdir` returned a live `dirent`, whose `d_name` is a
        // NUL-terminated byte string for the lifetime documented above.
        let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
        Ok(Some(std::ffi::OsString::from_vec(name.to_bytes().to_vec())))
    }
}

#[cfg(unix)]
impl Drop for OwnedDirectoryStream {
    fn drop(&mut self) {
        // SAFETY: this wrapper uniquely owns the stream returned by
        // `fdopendir`; it is closed exactly once here.
        unsafe {
            nix::libc::closedir(self.0.as_ptr());
        }
    }
}

/// Owner and mode policy for a child opened by [`PrivateDir::open_child_nofollow`]:
/// owned by the effective user and not group/other writable.
#[cfg(unix)]
fn check_private_child_dir(uid: u32, group_or_other_writable: bool) -> std::io::Result<()> {
    if uid != nix::unistd::geteuid().as_raw() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "private child directory is owned by another user",
        ));
    }
    if group_or_other_writable {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "private child directory is group/other writable",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn map_directory_open_error(error: nix::errno::Errno) -> std::io::Error {
    if matches!(error, nix::errno::Errno::ELOOP | nix::errno::Errno::ENOTDIR) {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path component is a symlink or not a directory",
        )
    } else {
        nix_io_error(error)
    }
}

/// Atomically replace `path` with owner-only contents using an unpredictable
/// same-directory temporary, file and directory sync, and cleanup limited to
/// the object this call created. A directory sync error is returned after
/// publication, so the new bytes may already be visible when this returns an
/// error.
///
/// The temporary file is created in the destination directory with the strict
/// permissions already applied, so readers can observe either the old private
/// file or the new private file, never a normal-umask intermediate. Windows
/// uses `MoveFileExW` with replace-existing semantics because Rust's standard
/// `rename` does not replace there.
///
/// The parent directory's mode is left unchanged: it may be shared (a
/// repository's git common dir, for example). A caller that needs a private
/// directory makes it one first with [`ensure_private_dir`].
pub fn write_owner_only_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = match path.parent() {
        Some(parent) if parent.as_os_str().is_empty() => Path::new("."),
        Some(parent) => parent,
        None => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{} has no parent directory", path.display()),
            ));
        }
    };
    // Reject a destination without a file name before creating a temporary.
    path.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} has no file name", path.display()),
        )
    })?;
    // Keep the temporary basename short regardless of the destination's valid
    // filesystem-specific name limit.
    let temporary = parent.join(format!(".thegn-tmp-{}", temp_token()));
    let file = write_owner_only_new_handle(&temporary, bytes)?;

    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            let extra = extra_hard_links(&metadata);
            if let Some(note) = hard_link_residue_note(path, extra) {
                tracing::warn!(target: "thegn::fsperm", path = %path.display(), "{note}");
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::debug!(%error, path = %path.display(), "unable to inspect replaced file for hard links")
        }
    }

    #[cfg(not(unix))]
    {
        drop(file);
    }
    #[cfg(windows)]
    let publish = replace_file(&temporary, path);
    #[cfg(not(windows))]
    let publish = std::fs::rename(&temporary, path);
    if let Err(error) = publish {
        #[cfg(unix)]
        cleanup_path_if_same(&temporary, file);
        #[cfg(not(unix))]
        cleanup_path(&temporary);
        return Err(error);
    }
    #[cfg(unix)]
    {
        let sync = inject_dir_sync().and_then(|()| sync_parent_dir(parent));
        finish_directory_sync(sync)?;
    }
    #[cfg(not(unix))]
    {
        finish_directory_sync(sync_parent_dir(parent))?;
    }
    Ok(())
}

#[cfg(windows)]
fn replace_file(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    let from = from
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let to = to
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let success = unsafe {
        MoveFileExW(
            from.as_ptr(),
            to.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if success == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// The file's unix permission bits (`mode & 0o777`), or `None` on platforms
/// with no mode bits (Windows, where the `restrict_*` calls write an owner-only
/// DACL instead). The read-back companion to `restrict_*`: a caller — or a test
/// — can assert the restriction took without growing a `#[cfg]` of its own, so
/// per-OS knowledge stays inside this seam.
pub fn mode_bits(path: &Path) -> std::io::Result<Option<u32>> {
    Ok(mode_bits_from_metadata(&std::fs::metadata(path)?))
}

/// The file's Unix permission bits including setuid/setgid/sticky (`mode &
/// 0o7777`), or `None` on platforms without Unix mode bits.
pub fn full_mode_bits(path: &Path) -> std::io::Result<Option<u32>> {
    Ok(full_mode_bits_from_metadata(&std::fs::metadata(path)?))
}

/// The permission bits from already-open file metadata, or `None` on
/// platforms with no mode bits.
pub fn mode_bits_from_metadata(_metadata: &std::fs::Metadata) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Some(_metadata.permissions().mode() & 0o777)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

fn file_metadata_changed(before: &std::fs::Metadata, after: &std::fs::Metadata) -> bool {
    before.len() != after.len()
        || before.modified().ok() != after.modified().ok()
        || mode_bits_from_metadata(before) != mode_bits_from_metadata(after)
}

/// Set a directory's mode to the mode a normal `mkdir` would receive under
/// the current process umask. This uses a sibling directory as a probe, so it
/// does not need to inspect or temporarily change the process-wide umask.
pub fn restore_normal_directory_mode(path: &Path) -> std::io::Result<()> {
    let metadata = std::fs::metadata(path)?;
    if !metadata.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path is not a directory",
        ));
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let probe = parent.join(format!(".thegn-dir-mode-{}", temp_token()));
    std::fs::create_dir(&probe)?;
    // Keep setuid/setgid/sticky too (`mode & 0o7777`): under a setgid parent a
    // normal mkdir inherits S_ISGID, and later files need the shared group.
    let mode_result =
        std::fs::metadata(&probe).map(|metadata| full_mode_bits_from_metadata(&metadata));
    let remove_result = std::fs::remove_dir(&probe);
    remove_result?;
    let mode = mode_result?;
    if let Some(mode) = mode {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        {
            let _mode = mode;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn skip_directory_chmod(
    is_dir: bool,
    owner_uid: u32,
    effective_uid: u32,
    mode: u32,
    unix_mode: u32,
) -> bool {
    is_dir && owner_uid == effective_uid && mode & 0o7777 == unix_mode
}

#[cfg_attr(windows, allow(unused_variables))]
fn restrict(path: &Path, unix_mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // Skip a redundant chmod: concurrent writers all re-assert the same mode on
        // a shared registry root, and on macOS a chmod racing an `openat(O_CREAT)`
        // in that directory can make the open fail spuriously with ENOENT. Only
        // skip our own directory: a foreign owner must still fail the chmod.
        if let Ok(meta) = std::fs::metadata(path)
            && skip_directory_chmod(
                meta.is_dir(),
                meta.uid(),
                nix::unistd::geteuid().as_raw(),
                meta.permissions().mode(),
                unix_mode,
            )
        {
            return Ok(());
        }
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(unix_mode))
    }
    #[cfg(windows)]
    {
        let powershell = crate::util::which_path("pwsh.exe")
            .or_else(|| crate::util::which_path("powershell.exe"))
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "PowerShell is required to install an owner-only Windows DACL",
                )
            })?;
        let status = std::process::Command::new(powershell)
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                windows_acl_script(),
            ])
            // The script is constant. Keeping the path in an environment value
            // avoids command-language interpolation for quotes/metacharacters.
            .env("THEGN_FSPERM_PATH", path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "PowerShell ACL hardening exited {:?} for {}",
                status.code(),
                path.display()
            )))
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Ok(())
    }
}

#[cfg(windows)]
fn windows_acl_script() -> &'static str {
    r#"$ErrorActionPreference = 'Stop'
$path = $env:THEGN_FSPERM_PATH
$item = Get-Item -LiteralPath $path
$acl = Get-Acl -LiteralPath $path
$acl.SetAccessRuleProtection($true, $false)
foreach ($rule in @($acl.Access)) { [void]$acl.RemoveAccessRuleAll($rule) }
$sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User
$inheritance = [System.Security.AccessControl.InheritanceFlags]::None
if ($item.PSIsContainer) {
  $inheritance = [System.Security.AccessControl.InheritanceFlags]::ContainerInherit -bor [System.Security.AccessControl.InheritanceFlags]::ObjectInherit
}
$rights = [System.Security.AccessControl.FileSystemRights]::FullControl
$propagation = [System.Security.AccessControl.PropagationFlags]::None
$allow = [System.Security.AccessControl.AccessControlType]::Allow
$ownerRule = [System.Security.AccessControl.FileSystemAccessRule]::new($sid, $rights, $inheritance, $propagation, $allow)
$acl.SetOwner($sid)
$acl.SetAccessRule($ownerRule)
Set-Acl -LiteralPath $path -AclObject $acl"#
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    /// SQLite locks its sidecars with POSIX locks, which the process loses when
    /// it closes any descriptor of the file. Opening one to tighten its mode
    /// dropped the locks of every connection already using it.
    #[cfg(target_os = "linux")]
    #[test]
    fn tightening_a_file_keeps_the_posix_locks_held_on_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thegn.db-shm");
        let file = std::fs::File::create(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        // SAFETY: an all-zero `flock` is valid: a whole-file lock at offset 0.
        let mut lock: nix::libc::flock = unsafe { std::mem::zeroed() };
        lock.l_type = nix::libc::F_WRLCK as _;
        nix::fcntl::fcntl(&file, nix::fcntl::FcntlArg::F_SETLK(&lock)).unwrap();
        let inode = format!(":{} ", file.metadata().unwrap().ino());
        let locked = || {
            std::fs::read_to_string("/proc/locks")
                .unwrap()
                .lines()
                .any(|line| line.contains("POSIX") && line.contains(&inode))
        };
        assert!(locked());

        restrict_existing_regular_to_owner(&path).unwrap();

        assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
        assert!(locked(), "tightening the mode released the lock");
    }

    #[test]
    fn private_write_temp_names_carry_no_pid_or_time() {
        let first = temp_token();
        let second = temp_token();
        let is_token = |token: &str| {
            token.len() == 32
                && token
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        };
        assert!(is_token(&first));
        assert!(is_token(&second));
        assert_ne!(first, second);

        let anchor = tempfile::tempdir().unwrap();
        let dir = ensure_private_dir_beneath(anchor.path(), Path::new("secrets")).unwrap();
        let destination = anchor.path().join("secrets/destination");
        std::fs::create_dir(&destination).unwrap();
        std::fs::write(destination.join("inner"), b"x").unwrap();
        assert!(
            dir.write_owner_only_atomic("destination", b"secret")
                .is_err()
        );
        assert!(
            std::fs::read_dir(anchor.path().join("secrets"))
                .unwrap()
                .all(|entry| !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(PRIVATE_TEMP_PREFIX))
        );
    }

    #[test]
    fn private_write_syncs_the_directory_after_publish() {
        DIR_SYNCS.set(0);
        let anchor = tempfile::tempdir().unwrap();
        let dir = ensure_private_dir_beneath(anchor.path(), Path::new("secrets")).unwrap();
        dir.write_owner_only_atomic("secret", b"new").unwrap();
        assert_eq!(DIR_SYNCS.get(), 1);
    }

    #[test]
    fn path_atomic_write_syncs_the_parent_directory() {
        DIR_SYNCS.set(0);
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("secret");
        write_owner_only_atomic(&destination, b"new").unwrap();
        assert_eq!(DIR_SYNCS.get(), 1);
    }

    #[test]
    fn private_write_dir_sync_failure_is_reported_after_publish() {
        let anchor = tempfile::tempdir().unwrap();
        let dir = ensure_private_dir_beneath(anchor.path(), Path::new("secrets")).unwrap();
        let destination = anchor.path().join("secrets/secret");
        let result = with_private_write_fault(PrivateWriteFault::DirSync, || {
            dir.write_owner_only_atomic("secret", b"published")
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(destination).unwrap(), b"published");
        assert!(
            std::fs::read_dir(anchor.path().join("secrets"))
                .unwrap()
                .all(|entry| !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(PRIVATE_TEMP_PREFIX))
        );
    }

    #[test]
    fn path_atomic_write_dir_sync_failure_is_reported_after_publish() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("secret");
        let result = with_private_write_fault(PrivateWriteFault::DirSync, || {
            write_owner_only_atomic(&destination, b"published")
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(destination).unwrap(), b"published");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn cleanup_leaves_a_substituted_temporary_untouched() {
        let anchor = tempfile::tempdir().unwrap();
        let dir = ensure_private_dir_beneath(anchor.path(), Path::new("secrets")).unwrap();
        let original_path = dir.path.join("temporary");
        let replacement_path = dir.path.join("replacement");
        std::fs::write(&original_path, b"original").unwrap();
        std::fs::write(&replacement_path, b"replacement").unwrap();
        let original = std::fs::metadata(&original_path).unwrap();
        let expected_original = (original.dev(), original.ino());
        std::fs::rename(replacement_path, &original_path).unwrap();
        unlink_if_same(&dir.fd, "temporary", expected_original);
        assert_eq!(std::fs::read(&original_path).unwrap(), b"replacement");

        let replacement = std::fs::metadata(&original_path).unwrap();
        unlink_if_same(&dir.fd, "temporary", (replacement.dev(), replacement.ino()));
        assert!(!original_path.exists());
    }

    #[test]
    fn path_cleanup_leaves_a_substituted_temporary_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let original_path = dir.path().join("temporary");
        let replacement_path = dir.path().join("replacement");
        std::fs::write(&original_path, b"original").unwrap();
        std::fs::write(&replacement_path, b"replacement").unwrap();
        let original = std::fs::File::open(&original_path).unwrap();
        std::fs::rename(replacement_path, &original_path).unwrap();

        cleanup_path_if_same(&original_path, original);

        assert_eq!(std::fs::read(&original_path).unwrap(), b"replacement");
    }

    #[test]
    fn owner_only_exclusive_sets_mode_through_the_handle() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        let _file = create_owner_only_exclusive(&path).unwrap();
        assert_eq!(mode_bits(&path).unwrap(), Some(0o600));
    }

    #[test]
    fn private_write_fchmod_failure_unlinks_the_temporary() {
        let anchor = tempfile::tempdir().unwrap();
        let dir = ensure_private_dir_beneath(anchor.path(), Path::new("secrets")).unwrap();
        let destination = anchor.path().join("secrets/secret.env");
        std::fs::write(&destination, b"OLD").unwrap();

        let result = with_private_write_fault(PrivateWriteFault::Fchmod, || {
            dir.write_owner_only_atomic("secret.env", b"CANARY")
        });

        assert!(result.is_err());
        assert_eq!(std::fs::read(&destination).unwrap(), b"OLD");
        let entries = std::fs::read_dir(anchor.path().join("secrets"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(
            entries
                .iter()
                .all(|name| !name.starts_with(PRIVATE_TEMP_PREFIX))
        );
        for entry in entries {
            assert!(
                !std::fs::read(anchor.path().join("secrets").join(entry))
                    .unwrap()
                    .windows(b"CANARY".len())
                    .any(|window| window == b"CANARY")
            );
        }
    }

    #[test]
    fn private_write_write_failure_unlinks_the_temporary() {
        let anchor = tempfile::tempdir().unwrap();
        let dir = ensure_private_dir_beneath(anchor.path(), Path::new("secrets")).unwrap();
        let destination = anchor.path().join("secrets/secret.env");
        std::fs::write(&destination, b"OLD").unwrap();

        let result = with_private_write_fault(PrivateWriteFault::Write, || {
            dir.write_owner_only_atomic("secret.env", b"CANARY")
        });

        assert!(result.is_err());
        assert_eq!(std::fs::read(&destination).unwrap(), b"OLD");
        let entries = std::fs::read_dir(anchor.path().join("secrets"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert!(
            entries
                .iter()
                .all(|name| !name.starts_with(PRIVATE_TEMP_PREFIX))
        );
        for entry in entries {
            assert!(
                !std::fs::read(anchor.path().join("secrets").join(entry))
                    .unwrap()
                    .windows(b"CANARY".len())
                    .any(|window| window == b"CANARY")
            );
        }
    }

    #[test]
    fn extra_hard_links_counts_only_links_beyond_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(
            extra_hard_links(&std::fs::symlink_metadata(&file).unwrap()),
            0
        );
        assert_eq!(
            extra_hard_links(&std::fs::symlink_metadata(dir.path()).unwrap()),
            0
        );
        std::fs::hard_link(&file, dir.path().join("linked")).unwrap();
        assert_eq!(
            extra_hard_links(&std::fs::symlink_metadata(&file).unwrap()),
            1
        );
    }

    #[test]
    fn hard_link_residue_note_only_describes_additional_links() {
        assert_eq!(hard_link_residue_note(Path::new("secret.env"), 0), None);
        let note = hard_link_residue_note(Path::new("secret.env"), 2).unwrap();
        assert!(note.contains("2 other hard link"));
        assert!(note.contains("secret.env"));
    }

    #[test]
    fn hard_linked_files_lists_only_regular_files_with_external_links() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::fs::write(&a, b"single").unwrap();
        std::fs::write(&b, b"linked").unwrap();
        std::fs::hard_link(&b, outside.path().join("outside")).unwrap();
        std::os::unix::fs::symlink(&b, dir.path().join("d")).unwrap();
        assert_eq!(hard_linked_files(dir.path()).unwrap(), vec![(b, 1)]);
        assert!(
            hard_linked_files(&dir.path().join("missing"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn private_atomic_replace_preserves_old_contents_through_other_hard_link() {
        let anchor = tempfile::tempdir().unwrap();
        let private = ensure_private_dir_beneath(anchor.path(), Path::new("p")).unwrap();
        let old_link = anchor.path().join("outside");
        private.write_owner_only_atomic("env", b"old").unwrap();
        std::fs::hard_link(private.path.join("env"), &old_link).unwrap();
        private.write_owner_only_atomic("env", b"new").unwrap();
        assert_eq!(std::fs::read(private.path.join("env")).unwrap(), b"new");
        assert_eq!(std::fs::read(old_link).unwrap(), b"old");
    }

    #[test]
    fn path_atomic_replace_preserves_old_contents_through_other_hard_link() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("env");
        let old_link = dir.path().join("outside");
        std::fs::write(&path, b"old").unwrap();
        std::fs::hard_link(&path, &old_link).unwrap();
        write_owner_only_atomic(&path, b"new").unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"new");
        assert_eq!(std::fs::read(old_link).unwrap(), b"old");
    }

    #[test]
    fn private_dir_beneath_creates_owner_only_components() {
        let anchor = tempfile::tempdir().unwrap();
        let dir = ensure_private_dir_beneath(anchor.path(), Path::new("a/b")).unwrap();
        assert_eq!(mode_bits(&anchor.path().join("a/b")).unwrap(), Some(0o700));
        assert_eq!(mode_bits(&dir.path).unwrap(), Some(0o700));
    }

    #[test]
    fn private_dir_beneath_allows_a_trusted_symlinked_anchor() {
        let anchor = tempfile::tempdir().unwrap();
        let link_parent = tempfile::tempdir().unwrap();
        let link = link_parent.path().join("anchor");
        std::os::unix::fs::symlink(anchor.path(), &link).unwrap();
        ensure_private_dir_beneath(&link, Path::new("secrets")).unwrap();
        assert_eq!(
            mode_bits(&anchor.path().join("secrets")).unwrap(),
            Some(0o700)
        );
    }

    #[test]
    fn private_dir_beneath_refuses_writable_intermediate_directory() {
        let anchor = tempfile::tempdir().unwrap();
        let intermediate = anchor.path().join("a");
        std::fs::create_dir(&intermediate).unwrap();
        std::fs::set_permissions(&intermediate, std::fs::Permissions::from_mode(0o770)).unwrap();
        assert_eq!(
            ensure_private_dir_beneath(anchor.path(), Path::new("a/b"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert!(!intermediate.join("b").exists());
    }

    #[test]
    fn private_dir_beneath_refuses_symlinked_components_and_files() {
        let anchor = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), anchor.path().join("a")).unwrap();
        assert_eq!(
            ensure_private_dir_beneath(anchor.path(), Path::new("a/b"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);

        std::fs::remove_file(anchor.path().join("a")).unwrap();
        std::fs::create_dir(anchor.path().join("a")).unwrap();
        std::os::unix::fs::symlink(outside.path(), anchor.path().join("a/b")).unwrap();
        assert_eq!(
            ensure_private_dir_beneath(anchor.path(), Path::new("a/b"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );

        std::fs::remove_file(anchor.path().join("a/b")).unwrap();
        std::fs::remove_dir(anchor.path().join("a")).unwrap();
        std::fs::write(anchor.path().join("a"), b"file").unwrap();
        assert_eq!(
            ensure_private_dir_beneath(anchor.path(), Path::new("a/b"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn private_dir_beneath_rejects_non_normal_relative_paths() {
        let anchor = tempfile::tempdir().unwrap();
        for rel in [Path::new(""), Path::new(".."), Path::new("/absolute")] {
            assert_eq!(
                ensure_private_dir_beneath(anchor.path(), rel)
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn private_dir_write_stays_anchored_after_parent_replacement() {
        let anchor = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let dir = ensure_private_dir_beneath(anchor.path(), Path::new("a/b")).unwrap();
        std::fs::rename(anchor.path().join("a"), anchor.path().join("a_moved")).unwrap();
        std::os::unix::fs::symlink(outside.path(), anchor.path().join("a")).unwrap();

        // A path-based write_owner_only_atomic at anchor/a/b would follow the replacement symlink.
        let published = dir
            .write_owner_only_atomic("secret.env", b"CANARY")
            .unwrap();
        let pinned = anchor.path().join("a_moved/b/secret.env");
        assert_eq!(published, anchor.path().join("a/b/secret.env"));
        assert_eq!(std::fs::read(pinned).unwrap(), b"CANARY");
        assert_eq!(
            mode_bits(&anchor.path().join("a_moved/b/secret.env")).unwrap(),
            Some(0o600)
        );
        assert!(!outside.path().join("secret.env").exists());
    }

    #[test]
    fn private_dir_stale_sweep_stays_anchored_after_parent_replacement() {
        let anchor = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let dir = ensure_private_dir_beneath(anchor.path(), Path::new("secrets")).unwrap();
        std::fs::write(anchor.path().join("secrets/old.env"), b"pinned").unwrap();
        std::fs::write(outside.path().join("different.env"), b"outside").unwrap();
        let moved = anchor.path().join("secrets_moved");
        std::fs::rename(anchor.path().join("secrets"), &moved).unwrap();
        std::os::unix::fs::symlink(outside.path(), anchor.path().join("secrets")).unwrap();

        assert_eq!(
            dir.remove_stale_files(
                "env",
                std::time::SystemTime::now(),
                std::time::Duration::ZERO,
            ),
            1
        );
        assert!(!moved.join("old.env").exists());
        assert_eq!(
            std::fs::read(outside.path().join("different.env")).unwrap(),
            b"outside"
        );
    }

    #[test]
    fn private_dir_stale_sweep_keeps_unix_socket() {
        use std::os::unix::net::UnixListener;

        let parent = tempfile::tempdir().unwrap();
        let dir_path = parent.path().join("private");
        std::fs::create_dir(&dir_path).unwrap();
        std::fs::set_permissions(&dir_path, std::fs::Permissions::from_mode(0o700)).unwrap();
        let dir = ensure_private_dir_beneath(parent.path(), Path::new("private")).unwrap();
        let socket_path = dir_path.join("sock.env");
        let _listener = UnixListener::bind(&socket_path).unwrap();

        assert_eq!(
            dir.remove_stale_files(
                "env",
                std::time::SystemTime::now(),
                std::time::Duration::ZERO,
            ),
            0
        );
        assert!(socket_path.exists());
    }

    #[test]
    fn private_dir_write_replaces_leaf_symlink_without_touching_victim() {
        let anchor = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join("victim");
        std::fs::write(&victim, b"untouched").unwrap();
        let dir = ensure_private_dir_beneath(anchor.path(), Path::new("secrets")).unwrap();
        std::os::unix::fs::symlink(&victim, anchor.path().join("secrets/secret.env")).unwrap();
        dir.write_owner_only_atomic("secret.env", b"CANARY")
            .unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");
        assert_eq!(
            std::fs::read(anchor.path().join("secrets/secret.env")).unwrap(),
            b"CANARY"
        );
    }

    #[test]
    fn private_dir_write_replaces_fifo_without_opening_it() {
        let anchor = tempfile::tempdir().unwrap();
        let dir = ensure_private_dir_beneath(anchor.path(), Path::new("secrets")).unwrap();
        let fifo = anchor.path().join("secrets/secret.env");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
        dir.write_owner_only_atomic("secret.env", b"CANARY")
            .unwrap();
        assert_eq!(std::fs::read(&fifo).unwrap(), b"CANARY");
        assert!(std::fs::metadata(&fifo).unwrap().is_file());
    }

    #[test]
    fn private_dir_write_cleans_temporary_file_when_destination_is_directory() {
        let anchor = tempfile::tempdir().unwrap();
        let dir = ensure_private_dir_beneath(anchor.path(), Path::new("secrets")).unwrap();
        std::fs::create_dir(anchor.path().join("secrets/secret.env")).unwrap();
        assert!(
            dir.write_owner_only_atomic("secret.env", b"CANARY")
                .is_err()
        );
        assert_eq!(
            std::fs::read_dir(anchor.path().join("secrets"))
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn private_dir_write_rejects_non_component_names() {
        let anchor = tempfile::tempdir().unwrap();
        let dir = ensure_private_dir_beneath(anchor.path(), Path::new("secrets")).unwrap();
        for name in ["", "../secret", "nested/name", "/absolute"] {
            assert_eq!(
                dir.write_owner_only_atomic(name, b"CANARY")
                    .unwrap_err()
                    .kind(),
                std::io::ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn single_link_regular_file_policy_accepts_one_link_and_rejects_hardlinks() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original");
        let linked = dir.path().join("linked");
        std::fs::write(&original, b"secret").unwrap();
        ensure_single_link_regular_file(&std::fs::metadata(&original).unwrap()).unwrap();
        ensure_single_link_regular_file(&std::fs::metadata(dir.path()).unwrap()).unwrap();
        std::fs::hard_link(&original, &linked).unwrap();
        let error = ensure_single_link_regular_file(&std::fs::metadata(&original).unwrap())
            .expect_err("multiple hardlinks must be refused");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn carried_permissions_keep_read_only_and_drop_group_access() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        let destination = dir.path().join("destination");
        std::fs::write(&source, b"old").unwrap();
        std::fs::write(&destination, b"new").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o444)).unwrap();
        std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(0o666)).unwrap();

        let source_metadata = std::fs::metadata(&source).unwrap();
        preserve_owner_only_permissions(&source_metadata, &destination).unwrap();

        let mode = std::fs::metadata(&destination)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o400);
    }

    #[test]
    fn atomic_write_rename_failure_errors_and_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("target");
        // A non-empty directory at the destination makes rename fail.
        std::fs::create_dir(&dest).unwrap();
        std::fs::write(dest.join("inner"), b"x").unwrap();
        let res = write_owner_only_atomic(&dest, b"CANARY");
        assert!(res.is_err(), "rename onto a non-empty dir must fail");
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["target".to_string()], "no temp left: {names:?}");
    }

    #[test]
    fn ensure_private_dir_refuses_symlink() {
        let t = tempfile::tempdir().unwrap();
        let real = t.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = t.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(ensure_private_dir(&link).is_err());
    }

    #[test]
    fn ensure_private_dir_refuses_file() {
        let t = tempfile::tempdir().unwrap();
        let f = t.path().join("file");
        std::fs::write(&f, b"x").unwrap();
        assert!(ensure_private_dir(&f).is_err());
    }

    #[test]
    fn ensure_private_dir_tightens_existing_dir() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path().join("d");
        std::fs::create_dir(&d).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_dir(&d).unwrap();
        assert_eq!(
            std::fs::metadata(&d).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn ensure_private_dir_creates_fresh_path_0700() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path().join("fresh");
        ensure_private_dir(&d).unwrap();
        assert!(d.is_dir());
        assert_eq!(
            std::fs::metadata(&d).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn ensure_private_dir_creates_missing_parents_owner_only() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path().join("parent").join("child");
        ensure_private_dir(&d).unwrap();
        for path in [t.path().join("parent"), d] {
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
    }

    #[test]
    fn restricts_to_0600_on_unix() {
        let p = std::env::temp_dir().join(format!("thegn-fsperm-{}", std::process::id()));
        std::fs::write(&p, b"secret").unwrap();
        restrict_to_owner(&p).unwrap();
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_file(&p); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn mode_bits_reads_back_the_restriction() {
        let p = std::env::temp_dir().join(format!("thegn-fsperm-read-{}", std::process::id()));
        std::fs::write(&p, b"secret").unwrap();
        restrict_to_owner(&p).unwrap();
        assert_eq!(mode_bits(&p).unwrap(), Some(0o600));
        let _ = std::fs::remove_file(&p); // best-effort: test cleanup: scratch removal must never fail the test
        assert!(mode_bits(&p).is_err(), "a missing path is an error");
    }

    #[test]
    fn restore_normal_directory_mode_uses_current_umask() {
        let temp = tempfile::tempdir().unwrap();
        let normal = temp.path().join("normal");
        let private = temp.path().join("private");
        std::fs::create_dir(&normal).unwrap();
        ensure_private_dir(&private).unwrap();
        assert_eq!(mode_bits(&private).unwrap(), Some(0o700));
        restore_normal_directory_mode(&private).unwrap();
        assert_eq!(mode_bits(&private).unwrap(), mode_bits(&normal).unwrap());
    }

    #[test]
    fn nofollow_reader_accepts_regular_files_and_refuses_symlinks() {
        use std::io::Read;
        let dir = std::env::temp_dir().join(format!(
            "thegn-fsperm-nofollow-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target");
        let link = dir.join("link");
        std::fs::write(&target, b"calendar").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let mut bytes = Vec::new();
        open_regular_file_nofollow(&target)
            .unwrap()
            .read_to_end(&mut bytes)
            .unwrap();
        assert_eq!(bytes, b"calendar");
        let error = open_regular_file_nofollow(&link).unwrap_err();
        assert!(error.to_string().contains("symlink"), "{error}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn nofollow_reader_opens_fifos_nonblocking_then_rejects_by_descriptor() {
        let dir = std::env::temp_dir().join(format!(
            "thegn-fsperm-fifo-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("calendar.ics");
        nix::unistd::mkfifo(
            &fifo,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        let error = open_regular_file_nofollow(&fifo).unwrap_err();
        assert!(error.to_string().contains("FIFO"), "{error}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn owner_only_create_is_0600_and_never_replaces() {
        let p = std::env::temp_dir().join(format!(
            "thegn-fsperm-create-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        write_owner_only_new(&p, b"first").unwrap();
        assert_eq!(mode_bits(&p).unwrap(), Some(0o600));
        assert_eq!(std::fs::read(&p).unwrap(), b"first");
        assert_eq!(
            write_owner_only_new(&p, b"second").unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read(&p).unwrap(), b"first");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn owner_only_atomic_replace_remains_0600() {
        let dir = std::env::temp_dir().join(format!(
            "thegn-fsperm-atomic-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("secret");
        write_owner_only_atomic(&path, b"first").unwrap();
        write_owner_only_atomic(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        assert_eq!(mode_bits(&path).unwrap(), Some(0o600));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn owner_only_atomic_leaves_the_parent_directory_mode_alone() {
        // THE-3379: the worktree rename intent lives in the git common dir; the
        // path-based writer must not chmod that (possibly shared) `.git` to 0700.
        let temp = tempfile::tempdir().unwrap();
        let shared = temp.path().join("shared-git-dir");
        std::fs::create_dir(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o2775)).unwrap();
        let before = std::fs::metadata(&shared).unwrap().permissions().mode() & 0o7777;
        write_owner_only_atomic(&shared.join("intent.json"), b"{}").unwrap();
        let after = std::fs::metadata(&shared).unwrap().permissions().mode() & 0o7777;
        assert_eq!(
            after, before,
            "parent mode changed: {before:o} -> {after:o}"
        );
        assert_eq!(mode_bits(&shared.join("intent.json")).unwrap(), Some(0o600));
    }

    #[test]
    fn owner_only_atomic_accepts_long_destination_names() {
        // THE-3379: keep within eCryptfs's 143-byte limit while ensuring the
        // old destination-derived temporary name would exceed that limit.
        let temp = tempfile::tempdir().unwrap();
        for name in ["a".repeat(128), "é".repeat(60)] {
            let destination = temp.path().join(&name);
            write_owner_only_atomic(&destination, b"long").unwrap();
            assert_eq!(std::fs::read(&destination).unwrap(), b"long");
            std::fs::remove_file(&destination).unwrap();
        }
        assert!(std::fs::read_dir(temp.path()).unwrap().next().is_none());
    }

    #[test]
    fn restore_normal_directory_mode_keeps_inherited_setgid() {
        // THE-3379: under a setgid (group-shared) parent a normal mkdir keeps
        // S_ISGID; restoring the normal mode must not strip it.
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("group-shared");
        std::fs::create_dir(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o2775)).unwrap();
        let full_mode =
            |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        #[cfg(target_os = "linux")]
        assert_eq!(
            full_mode(&parent) & 0o2000,
            0o2000,
            "Linux must allow the setgid test fixture"
        );
        let normal = parent.join("normal");
        let staging = parent.join("staging");
        std::fs::create_dir(&normal).unwrap();
        #[cfg(target_os = "linux")]
        assert_eq!(
            full_mode(&normal) & 0o2000,
            0o2000,
            "Linux mkdir under a setgid directory must inherit setgid"
        );
        ensure_private_dir(&staging).unwrap();
        restore_normal_directory_mode(&staging).unwrap();
        assert_eq!(full_mode(&staging), full_mode(&normal));
    }

    #[cfg(unix)]
    #[test]
    fn owner_only_atomic_publishes_bare_relative_name_and_syncs_current_dir() {
        // THE-3379: `Path::parent()` for a bare filename is an empty path.
        let name = format!(
            "thegn-relative-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let destination = Path::new(&name);
        write_owner_only_atomic(destination, b"relative").unwrap();
        assert_eq!(std::fs::read(destination).unwrap(), b"relative");
        assert_eq!(mode_bits(destination).unwrap(), Some(0o600));
        std::fs::remove_file(destination).unwrap();
    }

    #[test]
    fn file_type_checks_compare_the_whole_format_field() {
        // THE-3379: S_IFSOCK and S_IFLNK share bits with S_IFREG, and S_IFBLK
        // with S_IFDIR, so a `contains` test misclassifies them.
        use nix::sys::stat::SFlag;
        let sock = SFlag::S_IFSOCK.bits() | 0o600;
        let link = SFlag::S_IFLNK.bits() | 0o777;
        let blk = SFlag::S_IFBLK.bits() | 0o600;
        assert!(!mode_is_file_type(sock, SFlag::S_IFREG));
        assert!(!mode_is_file_type(link, SFlag::S_IFREG));
        assert!(!mode_is_file_type(blk, SFlag::S_IFDIR));
        assert!(mode_is_file_type(
            SFlag::S_IFREG.bits() | 0o644,
            SFlag::S_IFREG
        ));
        assert!(mode_is_file_type(
            SFlag::S_IFDIR.bits() | 0o700,
            SFlag::S_IFDIR
        ));
    }

    #[test]
    fn owner_only_atomic_rejects_paths_without_a_destination_name() {
        let error = write_owner_only_atomic(Path::new("/"), b"secret").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("has no parent directory"));

        let dir = std::env::temp_dir().join(format!(
            "thegn-fsperm-no-name-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let child = dir.join("child");
        std::fs::create_dir_all(&child).unwrap();
        let error = write_owner_only_atomic(&child.join(".."), b"secret").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("has no file name"));
        assert!(std::fs::read_dir(&child).unwrap().next().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_atomic_publish_removes_private_temporary_file() {
        let dir = std::env::temp_dir().join(format!(
            "thegn-fsperm-publish-failure-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let destination = dir.join("already-a-directory");
        std::fs::create_dir_all(&destination).unwrap();

        let error = write_owner_only_atomic(&destination, b"secret").unwrap_err();
        assert!(matches!(
            error.kind(),
            std::io::ErrorKind::IsADirectory
                | std::io::ErrorKind::AlreadyExists
                | std::io::ErrorKind::PermissionDenied
        ));
        assert_eq!(
            std::fs::read_dir(&dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>(),
            vec![destination.file_name().unwrap()]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restricts_dirs_to_0700_on_unix() {
        let d = std::env::temp_dir().join(format!("thegn-fsperm-dir-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        restrict_dir_to_owner(&d).unwrap();
        let mode = std::fs::metadata(&d).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let _ = std::fs::remove_dir_all(&d); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn private_dir_stale_sweep_removes_old_crash_residue_but_keeps_fresh() {
        let anchor = tempfile::tempdir().unwrap();
        let dir = ensure_private_dir_beneath(anchor.path(), Path::new("private")).unwrap();
        let residue = dir.path.join(".secret.tmp-1-2-3");
        let unrelated = dir.path.join("keep.txt");
        std::fs::write(&residue, b"temporary secret").unwrap();
        std::fs::set_permissions(&residue, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&unrelated, b"keep").unwrap();

        assert_eq!(
            dir.remove_stale_files(
                "env",
                std::time::SystemTime::now(),
                std::time::Duration::from_secs(60 * 60),
            ),
            0
        );
        assert!(residue.exists(), "fresh crash residue must remain");
        assert!(unrelated.exists());

        assert_eq!(
            dir.remove_stale_files(
                "env",
                std::time::SystemTime::now() + std::time::Duration::from_secs(2 * 60 * 60),
                std::time::Duration::from_secs(60 * 60),
            ),
            1
        );
        assert!(!residue.exists());
        assert!(unrelated.exists());
    }

    #[test]
    fn private_dir_stale_sweep_keeps_fifo_and_directory_residue() {
        let anchor = tempfile::tempdir().unwrap();
        let dir = ensure_private_dir_beneath(anchor.path(), Path::new("private")).unwrap();
        let residue_fifo = dir.path.join(".secret.tmp-9-9-9");
        let env_fifo = dir.path.join("pipe.env");
        let env_directory = dir.path.join("nested.env");
        nix::unistd::mkfifo(
            &residue_fifo,
            nix::sys::stat::Mode::from_bits_truncate(0o600),
        )
        .unwrap();
        nix::unistd::mkfifo(&env_fifo, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
        std::fs::create_dir(&env_directory).unwrap();

        assert_eq!(
            dir.remove_stale_files(
                "env",
                std::time::SystemTime::now(),
                std::time::Duration::ZERO
            ),
            0
        );
        assert!(residue_fifo.exists());
        assert!(env_fifo.exists());
        assert!(env_directory.is_dir());
    }

    #[test]
    fn private_dir_concurrent_writers_never_tear_or_leak() {
        let anchor = tempfile::tempdir().unwrap();
        let dir = ensure_private_dir_beneath(anchor.path(), Path::new("private")).unwrap();
        let destination = dir.path.join("secret.env");
        let writing = std::sync::atomic::AtomicBool::new(true);

        std::thread::scope(|scope| {
            let dir = &dir;
            let destination = &destination;
            let writing = &writing;
            let reader = scope.spawn(move || {
                while writing.load(std::sync::atomic::Ordering::Acquire) {
                    match std::fs::read(destination) {
                        Ok(bytes) => {
                            assert_eq!(bytes.len(), 64 * 1024);
                            assert!(bytes.iter().all(|byte| *byte == bytes[0]));
                            assert!((b'A'..=b'D').contains(&bytes[0]));
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => panic!("unable to read published secret: {error}"),
                    }
                }
            });
            let mut writers = Vec::new();
            for writer in 0..4 {
                let payload = vec![b'A' + writer; 64 * 1024];
                writers.push(scope.spawn(move || {
                    for _ in 0..50 {
                        dir.write_owner_only_atomic("secret.env", &payload).unwrap();
                    }
                }));
            }
            for writer in writers {
                writer.join().unwrap();
            }
            writing.store(false, std::sync::atomic::Ordering::Release);
            reader.join().unwrap();
        });

        let content = std::fs::read(&destination).unwrap();
        assert_eq!(content.len(), 64 * 1024);
        assert!(content.iter().all(|byte| *byte == content[0]));
        assert!((b'A'..=b'D').contains(&content[0]));
        assert_eq!(std::fs::read_dir(&dir.path).unwrap().count(), 1);
        assert_eq!(mode_bits(&destination).unwrap(), Some(0o600));
    }

    #[test]
    fn path_atomic_write_replaces_fifo_and_symlink_leaves_without_following() {
        let parent = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let fifo = parent.path().join("secret");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::from_bits_truncate(0o600)).unwrap();
        write_owner_only_atomic(&fifo, b"from fifo replacement").unwrap();
        assert_eq!(std::fs::read(&fifo).unwrap(), b"from fifo replacement");
        assert!(std::fs::metadata(&fifo).unwrap().is_file());
        assert_eq!(std::fs::read_dir(parent.path()).unwrap().count(), 1);

        let victim = outside.path().join("victim");
        std::fs::write(&victim, b"untouched").unwrap();
        std::fs::remove_file(&fifo).unwrap();
        std::os::unix::fs::symlink(&victim, &fifo).unwrap();
        write_owner_only_atomic(&fifo, b"from symlink replacement").unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");
        assert_eq!(std::fs::read(&fifo).unwrap(), b"from symlink replacement");
        assert!(std::fs::metadata(&fifo).unwrap().is_file());
        assert_eq!(std::fs::read_dir(parent.path()).unwrap().count(), 1);
    }

    #[test]
    fn open_private_dir_refuses_a_symlink_leaf_and_group_bits() {
        let root = tempfile::tempdir().unwrap();
        let private = root.path().join("private");
        ensure_private_dir(&private).unwrap();
        let link = root.path().join("link");
        create_symlink(&private, &link, true).unwrap();
        assert!(open_private_dir(&link).is_err());

        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o750)).unwrap();
        let error = open_private_dir(&private).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn pinned_directory_listings_start_at_independent_positions() {
        let root = tempfile::tempdir().unwrap();
        let private = root.path().join("private");
        ensure_private_dir(&private).unwrap();
        let pinned = open_private_dir(&private).unwrap();
        std::fs::write(private.join("first"), b"1").unwrap();
        std::fs::write(private.join("second"), b"2").unwrap();

        let mut first = pinned.file_names().unwrap();
        let mut second = pinned.file_names().unwrap();
        first.sort();
        second.sort();
        assert_eq!(
            first,
            vec![
                std::ffi::OsString::from("first"),
                std::ffi::OsString::from("second"),
            ]
        );
        assert_eq!(second, first);
    }

    #[test]
    fn failed_directory_stream_conversion_closes_the_fresh_descriptor() {
        use std::os::fd::AsRawFd;

        let file = tempfile::tempfile().unwrap();
        let fd: std::os::fd::OwnedFd = file.into();
        let raw_fd = fd.as_raw_fd();

        assert!(OwnedDirectoryStream::from_fd(fd).is_err());
        // SAFETY: `F_GETFD` accepts the raw descriptor integer and takes no
        // third argument; a closed descriptor is valid input for this check.
        let result = unsafe { nix::libc::fcntl(raw_fd, nix::libc::F_GETFD) };
        assert_eq!(result, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(nix::libc::EBADF)
        );
    }

    #[test]
    fn private_dir_ops_stay_anchored_after_the_path_is_swapped() {
        use std::io::Read;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secrets = root.path().join("secrets");
        ensure_private_dir(&secrets).unwrap();
        let pinned = open_private_dir(&secrets).unwrap();
        assert_eq!(pinned.path(), secrets.as_path());
        pinned
            .write_owner_only_atomic("present", b"inside")
            .unwrap();
        std::fs::write(outside.path().join("x"), b"canary").unwrap();

        std::fs::rename(&secrets, root.path().join("moved")).unwrap();
        create_symlink(outside.path(), &secrets, true).unwrap();

        assert!(!pinned.remove_file("x").unwrap());
        assert_eq!(std::fs::read(outside.path().join("x")).unwrap(), b"canary");
        assert!(pinned.entry_exists_nofollow("present").unwrap());
        assert!(pinned.file_names().unwrap().contains(&"present".into()));
        let mut content = Vec::new();
        pinned
            .open_regular_nofollow("present")
            .unwrap()
            .read_to_end(&mut content)
            .unwrap();
        assert_eq!(content, b"inside");
        assert!(pinned.remove_file("present").unwrap());
        assert!(!pinned.entry_exists_nofollow("present").unwrap());
        pinned.sync().unwrap();
        assert!(pinned.open_regular_nofollow("../x").is_err());
        assert!(pinned.entry_exists_nofollow("../x").is_err());
        assert!(pinned.remove_file("../x").is_err());
        pinned
            .write_owner_only_atomic("y", b"inside after swap")
            .unwrap();
        assert_eq!(
            std::fs::read(root.path().join("moved/y")).unwrap(),
            b"inside after swap"
        );
        assert!(!outside.path().join("y").exists());
        std::fs::write(outside.path().join("target"), b"outside").unwrap();
        create_symlink(
            &outside.path().join("target"),
            &root.path().join("moved/link"),
            false,
        )
        .unwrap();
        assert!(pinned.open_regular_nofollow("link").is_err());
    }

    #[test]
    fn private_dir_rename_child_replaces_destination() {
        let (_root, private, pinned) = pinned_private_fixture();
        std::fs::write(private.join("current"), b"new").unwrap();
        std::fs::write(private.join("previous"), b"old").unwrap();

        pinned.rename_child("current", "previous").unwrap();

        assert_eq!(std::fs::read(private.join("previous")).unwrap(), b"new");
        assert!(!private.join("current").exists());
    }

    fn pinned_private_fixture() -> (tempfile::TempDir, PathBuf, PrivateDir) {
        let root = tempfile::tempdir().unwrap();
        let private = root.path().join("private");
        ensure_private_dir(&private).unwrap();
        let pinned = open_private_dir(&private).unwrap();
        (root, private, pinned)
    }

    #[test]
    fn open_child_nofollow_matrix() {
        let (root, private, pinned) = pinned_private_fixture();
        // Absent: None, never created.
        assert!(pinned.open_child_nofollow("absent").unwrap().is_none());
        assert!(!private.join("absent").exists());
        // A regular file is not a directory.
        std::fs::write(private.join("file"), b"x").unwrap();
        assert!(pinned.open_child_nofollow("file").unwrap().is_none());
        // A symlink to a directory is never followed.
        let victim = root.path().join("victim");
        std::fs::create_dir(&victim).unwrap();
        create_symlink(&victim, &private.join("link"), true).unwrap();
        assert!(pinned.open_child_nofollow("link").unwrap().is_none());
        // Group/other writable is refused.
        std::fs::create_dir(private.join("loose")).unwrap();
        std::fs::set_permissions(
            private.join("loose"),
            std::fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        let error = pinned.open_child_nofollow("loose").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        // A read-only-for-others legacy directory and a private one open.
        std::fs::create_dir(private.join("legacy")).unwrap();
        std::fs::set_permissions(
            private.join("legacy"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let legacy = pinned.open_child_nofollow("legacy").unwrap().unwrap();
        assert_eq!(legacy.path(), private.join("legacy").as_path());
        // Non-component names are rejected.
        assert!(pinned.open_child_nofollow("../private").is_err());
        assert!(pinned.open_child_nofollow("a/b").is_err());
        // The child handle stays pinned after its path is swapped.
        std::fs::write(private.join("legacy/inside.log"), b"in").unwrap();
        std::fs::rename(private.join("legacy"), root.path().join("moved")).unwrap();
        create_symlink(&victim, &private.join("legacy"), true).unwrap();
        std::fs::write(victim.join("inside.log"), b"victim").unwrap();
        assert!(legacy.remove_file("inside.log").unwrap());
        assert_eq!(std::fs::read(victim.join("inside.log")).unwrap(), b"victim");
        assert!(!root.path().join("moved/inside.log").exists());
    }

    #[test]
    fn check_private_child_dir_refuses_a_foreign_owner() {
        let me = nix::unistd::geteuid().as_raw();
        assert!(check_private_child_dir(me, false).is_ok());
        assert_eq!(
            check_private_child_dir(me.wrapping_add(1), false)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            check_private_child_dir(me, true).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn metadata_nofollow_matrix() {
        let (root, private, pinned) = pinned_private_fixture();
        assert!(pinned.metadata_nofollow("absent").unwrap().is_none());
        std::fs::write(private.join("file.log"), b"12345").unwrap();
        let file = pinned.metadata_nofollow("file.log").unwrap().unwrap();
        assert!(file.is_file());
        assert_eq!(file.len(), 5);
        assert_eq!(file.nlink(), 1);
        std::fs::hard_link(private.join("file.log"), root.path().join("other")).unwrap();
        let linked = pinned.metadata_nofollow("file.log").unwrap().unwrap();
        assert_eq!(extra_hard_links(&linked), 1);
        let target = root.path().join("target.log");
        std::fs::write(&target, b"a much longer target").unwrap();
        create_symlink(&target, &private.join("link.log"), false).unwrap();
        let link = pinned.metadata_nofollow("link.log").unwrap().unwrap();
        assert!(link.file_type().is_symlink());
        std::fs::create_dir(private.join("dir")).unwrap();
        assert!(pinned.metadata_nofollow("dir").unwrap().unwrap().is_dir());
        nix::unistd::mkfifo(&private.join("fifo"), nix::sys::stat::Mode::S_IRWXU).unwrap();
        let fifo = pinned.metadata_nofollow("fifo").unwrap().unwrap();
        assert!(!fifo.is_file() && !fifo.is_dir());
        assert!(pinned.metadata_nofollow("../private").is_err());
    }

    #[test]
    fn remove_empty_child_dir_matrix() {
        let (root, private, pinned) = pinned_private_fixture();
        assert!(!pinned.remove_empty_child_dir("absent").unwrap());
        std::fs::create_dir(private.join("full")).unwrap();
        std::fs::write(private.join("full/keep.log"), b"x").unwrap();
        assert!(!pinned.remove_empty_child_dir("full").unwrap());
        assert!(private.join("full/keep.log").exists());
        std::fs::write(private.join("file"), b"x").unwrap();
        assert!(pinned.remove_empty_child_dir("file").is_err());
        assert!(private.join("file").exists());
        let victim = root.path().join("victim");
        std::fs::create_dir(&victim).unwrap();
        create_symlink(&victim, &private.join("link"), true).unwrap();
        assert!(pinned.remove_empty_child_dir("link").is_err());
        assert!(victim.is_dir());
        assert!(std::fs::symlink_metadata(private.join("link")).is_ok());
        std::fs::create_dir(private.join("empty")).unwrap();
        assert!(pinned.remove_empty_child_dir("empty").unwrap());
        assert!(!private.join("empty").exists());
        assert!(pinned.remove_empty_child_dir("../victim").is_err());
        assert!(victim.is_dir());
    }

    #[test]
    fn open_regular_nofollow_rejects_a_directory_entry() {
        let root = tempfile::tempdir().unwrap();
        let private = root.path().join("private");
        ensure_private_dir(&private).unwrap();
        std::fs::create_dir(private.join("child")).unwrap();
        let pinned = open_private_dir(&private).unwrap();

        let error = pinned.open_regular_nofollow("child").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn open_or_create_regular_nofollow_creates_an_owner_only_file_once() {
        let root = tempfile::tempdir().unwrap();
        let private = root.path().join("private");
        ensure_private_dir(&private).unwrap();
        let pinned = open_private_dir(&private).unwrap();

        let mut first = pinned.open_or_create_regular_nofollow("lock").unwrap();
        first.write_all(b"x").unwrap();
        let _second = pinned.open_or_create_regular_nofollow("lock").unwrap();

        assert_eq!(std::fs::metadata(private.join("lock")).unwrap().len(), 1);
        assert!(
            mode_bits(&private.join("lock"))
                .unwrap()
                .is_none_or(|mode| mode & 0o777 == 0o600)
        );
    }

    #[test]
    fn open_or_create_regular_nofollow_refuses_a_symlink_and_a_directory() {
        let root = tempfile::tempdir().unwrap();
        let private = root.path().join("private");
        ensure_private_dir(&private).unwrap();
        std::fs::create_dir(private.join("child")).unwrap();
        let outside = root.path().join("outside");
        std::fs::write(&outside, b"untouched").unwrap();
        let pinned = open_private_dir(&private).unwrap();

        assert_eq!(
            pinned
                .open_or_create_regular_nofollow("child")
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert!(pinned.open_or_create_regular_nofollow("../x").is_err());
        if let Err(error) = create_symlink(&outside, &private.join("link"), false) {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("could not create test symlink: {error}");
        }

        assert!(pinned.open_or_create_regular_nofollow("link").is_err());
        assert_eq!(std::fs::read(outside).unwrap(), b"untouched");
    }

    #[test]
    fn create_owner_only_exclusive_creates_once_and_rejects_invalid_names() {
        let root = tempfile::tempdir().unwrap();
        let private = root.path().join("private");
        ensure_private_dir(&private).unwrap();
        let pinned = open_private_dir(&private).unwrap();

        let file = pinned.create_owner_only_exclusive("created").unwrap();
        assert_eq!(file.metadata().unwrap().len(), 0);
        assert!(
            mode_bits(&private.join("created"))
                .unwrap()
                .is_none_or(|mode| mode & 0o777 == 0o600)
        );
        assert_eq!(
            pinned
                .create_owner_only_exclusive("created")
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert!(pinned.create_owner_only_exclusive("nested/name").is_err());
        assert!(pinned.create_owner_only_exclusive("../name").is_err());
    }

    #[test]
    fn create_owner_only_exclusive_refuses_a_symlink_name() {
        let root = tempfile::tempdir().unwrap();
        let private = root.path().join("private");
        ensure_private_dir(&private).unwrap();
        let outside = root.path().join("outside");
        std::fs::write(&outside, b"untouched").unwrap();
        if let Err(error) = create_symlink(&outside, &private.join("link"), false) {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("could not create test symlink: {error}");
        }

        let pinned = open_private_dir(&private).unwrap();
        assert!(pinned.create_owner_only_exclusive("link").is_err());
        assert_eq!(std::fs::read(&outside).unwrap(), b"untouched");
    }

    #[test]
    fn set_mode_for_test_round_trips_mode_bits() {
        let temp = tempfile::tempdir().unwrap();
        restrict_dir_to_owner(temp.path()).unwrap();
        let path = temp.path().join("mode-test");
        std::fs::write(&path, b"fixture").unwrap();
        match set_mode_for_test(&path, 0o640) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return,
            Err(error) => panic!("could not set fixture mode: {error}"),
        }
        assert_eq!(mode_bits(&path).unwrap(), Some(0o640));
    }

    #[test]
    fn secret_file_read_accepts_group_readable_symlink_targets_and_refuses_world_or_hard_links() {
        #[derive(Clone)]
        struct Capture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let temp = tempfile::tempdir().unwrap();
        restrict_dir_to_owner(temp.path()).unwrap();
        let path = temp.path().join("secret");
        std::fs::write(&path, b"tok").unwrap();
        restrict_to_owner(&path).unwrap();
        assert_eq!(read_owner_only_secret_file(&path, 16), Ok("tok".into()));

        match set_mode_for_test(&path, 0o440) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return,
            Err(error) => panic!("fixture mode: {error}"),
        }
        let capture = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .without_time()
            .with_ansi(false)
            .with_writer(move || Capture(writer.clone()))
            .finish();
        let result = tracing::subscriber::with_default(subscriber, || {
            read_owner_only_secret_file(&path, 16)
        });
        assert_eq!(result, Ok("tok".into()));
        let log = String::from_utf8(capture.lock().unwrap().clone()).unwrap();
        assert!(log.contains(&path.display().to_string()), "{log}");
        assert!(!log.contains("tok"), "{log}");
        restrict_to_owner(&path).unwrap();

        match set_mode_for_test(&path, 0o644) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return,
            Err(error) => panic!("fixture mode: {error}"),
        }
        assert!(matches!(
            read_owner_only_secret_file(&path, 16),
            Err(SecretFileError::Refused(reason)) if reason.contains("world-accessible")
        ));
        let world_link = temp.path().join("world-secret-link");
        match create_symlink(&path, &world_link, false) {
            Ok(()) => {
                assert!(matches!(
                    read_owner_only_secret_file(&world_link, 16),
                    Err(SecretFileError::Refused(reason)) if reason.contains("world-accessible")
                ));
                std::fs::remove_file(world_link).unwrap();
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
                ) => {}
            Err(error) => panic!("could not create world-readable fixture symlink: {error}"),
        }
        restrict_to_owner(&path).unwrap();

        let linked = temp.path().join("secret-link-name");
        std::fs::hard_link(&path, &linked).unwrap();
        assert!(matches!(
            read_owner_only_secret_file(&path, 16),
            Err(SecretFileError::Refused(reason)) if reason.contains("hard links")
        ));
        std::fs::remove_file(linked).unwrap();

        let symlink = temp.path().join("secret-symlink");
        match create_symlink(&path, &symlink, false) {
            Ok(()) => {
                assert_eq!(read_owner_only_secret_file(&symlink, 16), Ok("tok".into()));
                let dangling = temp.path().join("dangling-link");
                create_symlink(&temp.path().join("missing-target"), &dangling, false).unwrap();
                assert!(matches!(
                    read_owner_only_secret_file(&dangling, 16),
                    Err(SecretFileError::Refused(reason)) if reason.contains("dangling symlink")
                ));
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
                ) => {}
            Err(error) => panic!("could not create fixture symlink: {error}"),
        }
        assert_eq!(
            read_owner_only_secret_file(&temp.path().join("missing"), 16),
            Err(SecretFileError::NotFound)
        );
        assert!(matches!(
            read_owner_only_secret_file(temp.path(), 16),
            Err(SecretFileError::Refused(_))
        ));
    }

    #[test]
    fn secret_file_read_bounds_size_and_utf8() {
        let temp = tempfile::tempdir().unwrap();
        restrict_dir_to_owner(temp.path()).unwrap();
        let path = temp.path().join("secret");

        std::fs::write(&path, b"12345").unwrap();
        restrict_to_owner(&path).unwrap();
        assert!(matches!(
            read_owner_only_secret_file(&path, 4),
            Err(SecretFileError::Refused(reason)) if reason.contains("size limit")
        ));

        std::fs::write(&path, [0xff_u8]).unwrap();
        restrict_to_owner(&path).unwrap();
        assert!(matches!(
            read_owner_only_secret_file(&path, 4),
            Err(SecretFileError::Refused(reason)) if reason.contains("not valid UTF-8")
        ));

        std::fs::write(&path, b"1234").unwrap();
        restrict_to_owner(&path).unwrap();
        assert_eq!(read_owner_only_secret_file(&path, 4), Ok("1234".into()));
    }

    #[cfg(unix)]
    #[test]
    fn worker_secret_file_requires_exact_0600_on_the_open_handle() {
        let temp = tempfile::tempdir().unwrap();
        restrict_dir_to_owner(temp.path()).unwrap();
        let path = temp.path().join("worker-secret");
        std::fs::write(&path, b"worker-token").unwrap();
        set_mode_for_test(&path, 0o600).unwrap();
        assert_eq!(
            read_worker_secret_file(&path, 64),
            Ok("worker-token".into())
        );

        set_mode_for_test(&path, 0o640).unwrap();
        assert!(matches!(
            read_worker_secret_file(&path, 64),
            Err(SecretFileError::Refused(reason)) if reason.contains("exact mode 600")
        ));

        set_mode_for_test(&path, 0o4600).unwrap();
        assert!(matches!(
            read_worker_secret_file(&path, 64),
            Err(SecretFileError::Refused(reason)) if reason.contains("exact mode 600")
        ));
    }

    #[test]
    fn secret_file_read_error_and_foreign_owner_branches_are_covered() {
        let path = Path::new("fixture-token");
        assert!(matches!(
            secret_metadata(
                path,
                Err(std::io::Error::other("metadata fixture failure"))
            ),
            Err(SecretFileError::Refused(reason)) if reason.contains("metadata fixture failure")
        ));

        struct ReadFailure;
        impl std::io::Read for ReadFailure {
            fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("read fixture failure"))
            }
        }
        assert!(matches!(
            read_secret_bytes(ReadFailure, 16),
            Err(error) if error.to_string().contains("read fixture failure")
        ));

        assert!(matches!(
            check_secret_owner(path, owner_uid_allowed(1234, 5678)),
            Err(SecretFileError::Refused(reason)) if reason.contains("owned by another user")
        ));
        assert!(owner_uid_allowed(5678, 5678));
        assert!(owner_uid_allowed(0, 5678));
    }

    #[test]
    fn endpoint_socket_kind_table() {
        assert_eq!(
            classify_endpoint_socket_kind(true, 5, 5),
            EndpointSocket::Trusted
        );
        assert_eq!(
            classify_endpoint_socket_kind(true, 6, 5),
            EndpointSocket::ForeignOwner
        );
        assert_eq!(
            classify_endpoint_socket_kind(false, 5, 5),
            EndpointSocket::NotSocket
        );
        assert_eq!(
            classify_endpoint_socket_kind(false, 6, 5),
            EndpointSocket::NotSocket
        );
    }

    #[test]
    fn endpoint_socket_classifies_missing_regular_symlink_and_socket_paths() {
        use std::os::unix::fs::symlink;
        use std::os::unix::net::UnixListener;

        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let missing = temp.path().join("missing.sock");
        assert_eq!(classify_endpoint_socket(&missing), EndpointSocket::Missing);

        let regular = temp.path().join("regular");
        std::fs::File::create(&regular).unwrap();
        assert_eq!(
            classify_endpoint_socket(&regular),
            EndpointSocket::NotSocket
        );

        assert_eq!(
            classify_endpoint_socket(temp.path()),
            EndpointSocket::NotSocket
        );

        let uninspectable = regular.join("child.sock");
        assert_eq!(
            classify_endpoint_socket(&uninspectable),
            EndpointSocket::Unverifiable
        );

        let socket = temp.path().join("s.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        assert_eq!(classify_endpoint_socket(&socket), EndpointSocket::Trusted);

        let link = temp.path().join("link");
        symlink(&socket, &link).unwrap();
        assert_eq!(classify_endpoint_socket(&link), EndpointSocket::NotSocket);
    }

    #[test]
    fn rooted_dir_child_handle_survives_symlink_swap() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let child_path = root.join("a");
        std::fs::create_dir(&child_path).unwrap();

        let rooted = open_rooted_dir(&root).unwrap();
        let child = rooted.ensure_child_dir("a").unwrap();
        let moved = root.join("moved");
        std::fs::rename(&child_path, &moved).unwrap();
        if let Err(error) = create_symlink(&outside, &child_path, true) {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("create directory symlink fixture: {error}");
        }

        child.publish_file("f", b"x").unwrap();
        assert!(!outside.join("f").exists());
        assert_eq!(std::fs::read(moved.join("f")).unwrap(), b"x");
    }

    #[test]
    fn rooted_dir_refuses_symlink_root_component_and_leaf() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();

        let root_link = temp.path().join("root-link");
        if let Err(error) = create_symlink(&root, &root_link, true) {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("create root symlink fixture: {error}");
        }
        assert!(open_rooted_dir(&root_link).is_err());

        let rooted = open_rooted_dir(&root).unwrap();
        create_symlink(&outside, &root.join("child-link"), true).unwrap();
        assert!(matches!(
            rooted.ensure_child_dir("child-link"),
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput
        ));

        let target = outside.join("leaf-target");
        std::fs::write(&target, b"safe").unwrap();
        create_symlink(&target, &root.join("leaf-link"), false).unwrap();
        assert!(matches!(
            rooted.publish_file("leaf-link", b"overwrite"),
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput
        ));
        assert_eq!(std::fs::read(&target).unwrap(), b"safe");
    }

    #[test]
    fn rooted_dir_publish_keeps_existing_mode() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let file = root.join("file");
        std::fs::write(&file, b"old").unwrap();
        if mode_bits(&file).unwrap().is_none() {
            return;
        }
        set_mode_for_test(&file, 0o640).unwrap();

        open_rooted_dir(root)
            .unwrap()
            .publish_file("file", b"new")
            .unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        assert_eq!(mode_bits(&file).unwrap(), Some(0o640));
    }

    #[test]
    fn rooted_dir_publish_drops_setuid_and_setgid_from_existing_mode() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let file = root.join("tool");
        std::fs::write(&file, b"old").unwrap();
        set_mode_for_test(&file, 0o6755).unwrap();
        // The kernel may silently drop setgid for a group the test user is
        // not in, but the owner can always set setuid.
        let before = full_mode_bits(&file).unwrap().unwrap();
        assert_ne!(before & 0o4000, 0, "fixture mode {before:o}");

        // Empty contents: no write(2) reaches the kernel, so nothing but the
        // publish itself can clear the special bits.
        open_rooted_dir(root)
            .unwrap()
            .publish_file("tool", b"")
            .unwrap();
        assert_eq!(full_mode_bits(&file).unwrap(), Some(0o755));
    }

    #[test]
    fn rooted_dir_publish_stages_replacements_owner_only_under_permissive_umask() {
        const CHILD_ENV: &str = "THEGN_FSPERM_PUBLISH_STAGE_UMASK_CHILD";
        if std::env::var_os(CHILD_ENV).is_none() {
            use std::os::unix::process::CommandExt;
            let executable = std::env::current_exe().expect("test executable path");
            let mut command = std::process::Command::new(executable);
            command
                .args([
                    "--exact",
                    "fsperm::tests::rooted_dir_publish_stages_replacements_owner_only_under_permissive_umask",
                    "--nocapture",
                ])
                .env(CHILD_ENV, "1");
            // SAFETY: the pre-exec closure only invokes umask, which is async-signal-safe.
            unsafe {
                command.pre_exec(|| {
                    // SAFETY: this changes only the child process's file-creation mask.
                    libc::umask(0);
                    Ok(())
                });
            }
            let output = command.output().expect("run permissive-umask child");
            assert!(
                output.status.success(),
                "status={} stdout={} stderr={}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let existing = root.join("secret");
        std::fs::write(&existing, b"old").unwrap();
        set_mode_for_test(&existing, 0o640).unwrap();

        let rooted = open_rooted_dir(root).unwrap();
        let (result, staged_mode) =
            observe_publish_stage_mode(|| rooted.publish_file("secret", b"new"));
        result.unwrap();
        assert_eq!(staged_mode, Some(0o600));
        assert_eq!(std::fs::read(&existing).unwrap(), b"new");
        assert_eq!(mode_bits(&existing).unwrap(), Some(0o640));

        rooted.publish_file("fresh", b"new").unwrap();
        assert_eq!(mode_bits(&root.join("fresh")).unwrap(), Some(0o666));
    }

    #[test]
    fn rooted_dir_same_dir_as_detects_a_swapped_path() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let outside = temp.path().join("outside");
        let moved = temp.path().join("moved");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let rooted = open_rooted_dir(&root).unwrap();

        assert!(rooted.same_dir_as(&root).unwrap());
        std::fs::rename(&root, &moved).unwrap();
        if let Err(error) = create_symlink(&outside, &root, true) {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("create swapped root symlink fixture: {error}");
        }
        assert!(!rooted.same_dir_as(&root).unwrap());
        assert!(rooted.same_dir_as(&moved).unwrap());
    }

    #[test]
    fn rooted_dir_remove_child_tree_removes_a_nested_tree() {
        let temp = tempfile::tempdir().unwrap();
        let stage = temp.path().join("stage");
        std::fs::create_dir_all(stage.join("a/b")).unwrap();
        std::fs::write(stage.join("a/b/file"), b"payload").unwrap();
        std::fs::write(stage.join("ro"), b"read only").unwrap();
        std::fs::set_permissions(stage.join("ro"), std::fs::Permissions::from_mode(0o444)).unwrap();
        std::fs::create_dir(stage.join("empty")).unwrap();
        let rooted = open_rooted_dir(temp.path()).unwrap();

        assert!(rooted.remove_child_tree("stage").unwrap());
        assert!(!stage.exists());
        assert!(!rooted.remove_child_tree("stage").unwrap());

        let deep = temp.path().join("deep");
        let mut nested = deep.clone();
        for _ in 0..=RootedDir::REMOVE_TREE_MAX_DEPTH {
            nested.push("d");
        }
        std::fs::create_dir_all(&nested).unwrap();
        assert!(matches!(
            rooted.remove_child_tree("deep"),
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput
        ));
    }

    #[test]
    fn rooted_dir_remove_child_tree_stays_in_the_pinned_dir_after_a_swap() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let moved = temp.path().join("moved");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::create_dir(root.join("stage")).unwrap();
        std::fs::write(root.join("stage/marker"), b"staged").unwrap();
        std::fs::create_dir(outside.join("stage")).unwrap();
        std::fs::write(outside.join("stage/keep"), b"safe").unwrap();
        let rooted = open_rooted_dir(&root).unwrap();

        std::fs::rename(&root, &moved).unwrap();
        if let Err(error) = create_symlink(&outside, &root, true) {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("create swapped root symlink fixture: {error}");
        }
        assert!(rooted.remove_child_tree("stage").unwrap());

        assert!(!moved.join("stage").exists());
        assert_eq!(std::fs::read(outside.join("stage/keep")).unwrap(), b"safe");
    }

    #[test]
    fn rooted_dir_remove_child_tree_never_follows_a_symlink_inside() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("keep"), b"safe").unwrap();
        std::fs::create_dir(root.join("stage")).unwrap();
        if let Err(error) = create_symlink(&outside, &root.join("stage/link"), true) {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("create child symlink fixture: {error}");
        }
        let rooted = open_rooted_dir(&root).unwrap();

        assert!(rooted.remove_child_tree("stage").unwrap());
        assert_eq!(std::fs::read(outside.join("keep")).unwrap(), b"safe");
    }

    #[test]
    fn rooted_dir_remove_child_tree_refuses_a_bad_name() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("stage")).unwrap();
        let rooted = open_rooted_dir(temp.path()).unwrap();

        for name in ["..", "a/b", ""] {
            assert!(matches!(
                rooted.remove_child_tree(name),
                Err(error) if error.kind() == std::io::ErrorKind::InvalidInput
            ));
        }
        assert!(matches!(
            rooted.remove_tree_entry(std::ffi::OsStr::new("../stage"), 0),
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput
        ));
        assert!(temp.path().join("stage").is_dir());
    }

    #[test]
    fn rooted_dir_rename_child_noreplace_refuses_an_existing_child() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("stage")).unwrap();
        let dest = temp.path().join("dest");
        std::fs::create_dir(&dest).unwrap();
        std::fs::write(dest.join("keep"), b"existing").unwrap();
        let rooted = open_rooted_dir(temp.path()).unwrap();

        let result = rooted.rename_child_noreplace("stage", "dest");
        assert!(matches!(
            result,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists
        ));
        assert!(temp.path().join("stage").is_dir());
        assert_eq!(std::fs::read(dest.join("keep")).unwrap(), b"existing");
    }

    #[test]
    fn rooted_dir_rename_child_stays_in_the_pinned_dir_after_a_swap() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let moved = temp.path().join("moved");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::create_dir(root.join("stage")).unwrap();
        let rooted = open_rooted_dir(&root).unwrap();

        std::fs::rename(&root, &moved).unwrap();
        if let Err(error) = create_symlink(&outside, &root, true) {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("create swapped root symlink fixture: {error}");
        }
        rooted.rename_child_noreplace("stage", "dest").unwrap();

        assert!(moved.join("dest").is_dir());
        assert!(!outside.join("dest").exists());
    }

    #[test]
    fn rooted_dir_read_regular_returns_bytes_or_none() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("f"), b"abc").unwrap();
        let rooted = open_rooted_dir(temp.path()).unwrap();
        assert_eq!(rooted.read_regular("f", 3).unwrap(), Some(b"abc".to_vec()));
        assert_eq!(rooted.read_regular("missing", 3).unwrap(), None);
        assert!(matches!(
            rooted.read_regular("f", 2),
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData
        ));
    }

    /// A reader that fails the test if anything reads from it.
    struct UnreadableReader;

    impl std::io::Read for UnreadableReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            panic!("an entry larger than the limit must be refused before it is read");
        }
    }

    #[test]
    fn bounded_read_refuses_an_oversized_handle_before_reading() {
        let error = read_bounded(
            UnreadableReader,
            64 * 1024 * 1024 + 1,
            64 * 1024 * 1024,
            "big",
        )
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "big");
    }

    #[test]
    fn bounded_read_reports_capacity_overflow_without_panicking() {
        let error =
            read_bounded(&b""[..], usize::MAX as u64, usize::MAX as u64, "big").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::OutOfMemory);
    }

    #[test]
    fn bounded_read_still_refuses_a_file_that_grew_past_the_limit() {
        // The handle reported 2 bytes, but 5 arrive: the `limit + 1` bound holds.
        let error = read_bounded(&b"abcde"[..], 2, 3, "big").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(read_bounded(&b"abc"[..], 3, 3, "big").unwrap(), b"abc");
    }

    #[test]
    fn pinned_reads_refuse_a_sparse_oversized_entry_and_accept_one_at_the_limit() {
        let limit = 1024 * 1024;
        let (_root, private, pinned) = pinned_private_fixture();
        let big = std::fs::File::create(private.join("big")).unwrap();
        big.set_len(limit + 1).unwrap();
        drop(big);
        std::fs::write(private.join("exact"), vec![7u8; limit as usize]).unwrap();
        let rooted = open_rooted_dir(&private).unwrap();

        assert!(matches!(
            pinned.read_regular("big", limit),
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData
        ));
        assert!(matches!(
            rooted.read_regular_entry("big", limit),
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData
        ));
        assert_eq!(
            pinned
                .read_regular("exact", limit)
                .unwrap()
                .map(|b| b.len()),
            Some(limit as usize)
        );
        assert_eq!(
            rooted
                .read_regular("exact", limit)
                .unwrap()
                .map(|b| b.len()),
            Some(limit as usize)
        );
    }

    #[test]
    fn rooted_dir_read_regular_refuses_a_symlink_leaf() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(&outside, b"safe").unwrap();
        let rooted = open_rooted_dir(&root).unwrap();
        if let Err(error) = create_symlink(&outside, &root.join("link"), false) {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("create leaf symlink fixture: {error}");
        }
        assert!(matches!(
            rooted.read_regular("link", 10),
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput
        ));
        assert_eq!(std::fs::read(&outside).unwrap(), b"safe");
    }

    #[test]
    fn rooted_dir_read_open_child_dir_never_creates() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::create_dir(root.join("existing")).unwrap();
        let rooted = open_rooted_dir(&root).unwrap();
        assert!(rooted.open_child_dir("absent").unwrap().is_none());
        assert!(!root.join("absent").exists());
        assert!(rooted.open_child_dir("existing").unwrap().is_some());
        if let Err(error) = create_symlink(&outside, &root.join("link"), true) {
            if matches!(
                error.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) {
                return;
            }
            panic!("create child directory symlink fixture: {error}");
        }
        assert!(matches!(
            rooted.open_child_dir("link"),
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput
        ));
    }

    #[test]
    fn single_component_names_with_a_trailing_separator_or_dot_never_follow_a_leaf_symlink() {
        // `Path::components` drops a trailing `/` or `/.`, but the kernel
        // resolves `link/` and `link/.` THROUGH the symlink, defeating
        // O_NOFOLLOW / AT_SYMLINK_NOFOLLOW.
        let (root, private, pinned) = pinned_private_fixture();
        let victim = root.path().join("victim");
        std::fs::create_dir(&victim).unwrap();
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o700)).unwrap();
        let sentinel = victim.join("sentinel");
        std::fs::write(&sentinel, b"keep me").unwrap();
        create_symlink(&victim, &private.join("link"), true).unwrap();
        for name in ["link/", "link/.", "link//", "link/./"] {
            assert!(single_component(name).is_err(), "{name:?} accepted");
            assert!(pinned.open_child_nofollow(name).is_err(), "{name:?} opened");
            assert!(pinned.metadata_nofollow(name).is_err(), "{name:?} stat");
            assert!(
                pinned.entry_exists_nofollow(name).is_err(),
                "{name:?} exists"
            );
        }
        let rooted = open_rooted_dir(&private).unwrap();
        assert!(rooted.open_child_dir("link/").is_err());
        assert!(rooted.ensure_child_dir("link/.").is_err());
        assert!(rooted.remove_child_tree("link/").is_err());
        assert!(victim.is_dir());
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"keep me");
        // Plain single names keep working.
        assert!(single_component("link").is_ok());
        assert!(single_component(".hidden").is_ok());
    }

    #[test]
    fn following_secret_open_reports_a_symlink_loop_not_a_symlink() {
        let root = tempfile::tempdir().unwrap();
        let a = root.path().join("a");
        let b = root.path().join("b");
        create_symlink(&b, &a, false).unwrap();
        create_symlink(&a, &b, false).unwrap();
        let error = open_regular_file_following(&a).unwrap_err();
        assert!(
            !error
                .to_string()
                .contains("is a symlink, not a regular file"),
            "{error}"
        );
        assert_eq!(error.raw_os_error(), Some(nix::libc::ELOOP));
        let SecretFileError::Refused(reason) = read_owner_only_secret_file(&a, 64).unwrap_err()
        else {
            panic!("a symlink loop is not a missing file");
        };
        assert!(
            !reason.contains("is a symlink, not a regular file"),
            "{reason}"
        );
        // The no-follow open still names the leaf symlink.
        let error = open_regular_file_nofollow(&a).unwrap_err();
        assert!(error.to_string().contains("could not resolve"));
    }

    #[test]
    fn nofollow_open_reports_intermediate_symlink_loop_as_path_resolution_failure() {
        let root = tempfile::tempdir().unwrap();
        let loop_dir = root.path().join("loop");
        create_symlink(&loop_dir, &loop_dir, false).unwrap();

        let path = loop_dir.join("config");
        let error = open_regular_file_nofollow(&path).unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("could not resolve"), "{error}");
        assert!(
            !error
                .to_string()
                .contains("is a symlink, not a regular file")
        );
    }

    #[test]
    fn hard_link_scan_skips_an_entry_removed_mid_scan() {
        let root = tempfile::tempdir().unwrap();
        let gone = root.path().join("gone");
        let linked = root.path().join("linked");
        let outside = root.path().join("outside");
        std::fs::write(&gone, b"vanished").unwrap();
        std::fs::write(&linked, b"still here").unwrap();
        std::fs::hard_link(&linked, &outside).unwrap();
        // The scan has listed both names, then the first disappears before
        // its metadata lookup. The later hard-linked entry must still report.
        std::fs::remove_file(&gone).unwrap();

        assert_eq!(
            hard_linked_paths(vec![gone, linked.clone()], hard_link_entry_extra).unwrap(),
            vec![(linked, 1)]
        );
    }

    #[test]
    fn startup_log_rotation_accepts_a_bare_relative_name() {
        let name = format!(
            "thegn-rotate-relative-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let active = PathBuf::from(&name);
        let rotated = PathBuf::from(format!("{name}.1"));
        if active.exists() {
            std::fs::remove_file(&active).unwrap();
        }
        if rotated.exists() {
            std::fs::remove_file(&rotated).unwrap();
        }
        std::fs::write(&active, b"0123456789").unwrap();
        restrict_to_owner(&active).unwrap();

        let result = rotate_log_if_over(&active, 4);
        let rotated_contents = std::fs::read(&rotated).ok();
        let active_exists = active.exists();
        if active.exists() {
            std::fs::remove_file(&active).unwrap();
        }
        if rotated.exists() {
            std::fs::remove_file(&rotated).unwrap();
        }

        assert!(result.unwrap());
        assert!(!active_exists);
        assert_eq!(rotated_contents.as_deref(), Some(&b"0123456789"[..]));
    }

    #[test]
    fn ensure_private_dir_refuses_symlink_with_trailing_separator_or_dot() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = root.path().join("link");
        create_symlink(&target, &link, true).unwrap();

        for suffix in ["/", "/.", "//", "/./"] {
            let mut text = link.as_os_str().to_os_string();
            text.push(suffix);
            let candidate = PathBuf::from(text);
            assert!(
                ensure_private_dir(&candidate).is_err(),
                "symlink accepted with suffix {suffix:?}"
            );
        }
        assert_eq!(mode_bits(&target).unwrap(), Some(0o755));
    }

    #[test]
    fn directory_openers_refuse_symlink_with_trailing_separator_or_dot() {
        let root = tempfile::tempdir().unwrap();
        let outside = root.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        restrict_dir_to_owner(&outside).unwrap();
        let link = root.path().join("link");
        create_symlink(&outside, &link, true).unwrap();
        let with_suffix = |path: &Path, suffix: &str| {
            let mut text = path.as_os_str().to_os_string();
            text.push(suffix);
            PathBuf::from(text)
        };

        for suffix in ["/", "/.", "//", "/./"] {
            let candidate = with_suffix(&link, suffix);
            assert!(
                open_private_dir(&candidate).is_err(),
                "open_private_dir opened symlink with suffix {suffix:?}"
            );
            assert!(
                open_rooted_dir(&candidate).is_err(),
                "open_rooted_dir opened symlink with suffix {suffix:?}"
            );
            assert!(
                open_rooted_dir_for_publication(&candidate).is_err(),
                "open_rooted_dir_for_publication opened symlink with suffix {suffix:?}"
            );
            assert!(
                open_log_dir(&candidate).is_err(),
                "open_log_dir opened symlink with suffix {suffix:?}"
            );
        }

        let trailing_outside = with_suffix(&outside, "/");
        assert!(open_private_dir(&trailing_outside).is_ok());
        assert!(open_rooted_dir(&trailing_outside).is_ok());
        assert!(open_rooted_dir_for_publication(&trailing_outside).is_ok());
        assert!(open_log_dir(&trailing_outside).is_ok());
        let dotted_outside = with_suffix(&outside, "/.");
        assert!(open_rooted_dir(&dotted_outside).is_ok());
    }

    #[test]
    fn directory_chmod_skip_requires_current_owner() {
        assert!(skip_directory_chmod(true, 5, 5, 0o700, 0o700));
        assert!(!skip_directory_chmod(true, 6, 5, 0o700, 0o700));
        assert!(!skip_directory_chmod(false, 5, 5, 0o600, 0o600));
        assert!(!skip_directory_chmod(true, 5, 5, 0o750, 0o700));
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::path_without_trailing_separator_or_dot;
    use std::path::Path;

    #[test]
    fn path_trimming_preserves_the_original_windows_spelling() {
        assert_eq!(
            path_without_trailing_separator_or_dot(Path::new(r"C:\safe\C:other\")),
            Path::new(r"C:\safe\C:other")
        );
        assert_eq!(
            path_without_trailing_separator_or_dot(Path::new(r"C:\safe\C:other\.")),
            Path::new(r"C:\safe\C:other")
        );
        assert_eq!(
            path_without_trailing_separator_or_dot(Path::new(r"\\?\C:\safe\C:other\")),
            Path::new(r"\\?\C:\safe\C:other")
        );
    }
}
