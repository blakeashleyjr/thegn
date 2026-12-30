//! Small shared helpers: XDG paths, tilde expansion, slugify, age formatting,
//! and thin subprocess wrappers (git / generic commands).

use crate::msg;
use crate::sandbox_backend::{HostOs, host_os};
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    Arc, Condvar, Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

/// True when this process can open `/dev/kvm` for reading and writing.
///
/// Existence is not access: the node is present on many hosts where the user is
/// not in the `kvm` group (or the node is `0600`), and a container started with
/// libkrun then fails at create. Opening the node read-write is the real test;
/// it issues no ioctl and changes no device state. This is the one KVM probe the
/// sandbox runtime gate and `thegn doctor` share.
///
/// Callers must only use it for a local Linux engine: a remote placement or a
/// macOS podman machine runs the engine on another machine, where this host's
/// answer means nothing.
pub fn kvm_accessible() -> bool {
    can_open_read_write(Path::new("/dev/kvm"))
}

fn can_open_read_write(path: &Path) -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .is_ok()
}

fn env_os(key: &str) -> Option<OsString> {
    std::env::var_os(key)
}

/// `key`'s value when it is set and non-empty. An exported-but-empty variable
/// (`HOME=`, `XDG_CONFIG_HOME=`) means "unset" by convention; taking it
/// literally yields `""`, and every path joined onto it is then RELATIVE to
/// whatever directory thegn happened to start in.
fn env_nonempty(env: &dyn Fn(&str) -> Option<OsString>, key: &str) -> Option<PathBuf> {
    env(key)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// An XDG base-directory variable. The spec: "If an implementation encounters a
/// relative path in any of these variables it should consider the path invalid
/// and ignore it", and an empty one means the default. Inspect the encoded
/// spelling directly because these are Unix-convention values and the check
/// must not depend on the platform the code is compiled for.
fn env_xdg_dir(env: &dyn Fn(&str) -> Option<OsString>, key: &str) -> Option<PathBuf> {
    env_nonempty(env, key).filter(|dir| dir.as_os_str().as_encoded_bytes().first() == Some(&b'/'))
}

/// Like [`home_for`], but `None` when the platform's home variable is unset
/// or empty instead of falling back to `/` or `C:\`.
pub fn home_optional_for(os: HostOs, env: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    match os {
        HostOs::Windows => env_nonempty(env, "USERPROFILE"),
        _ => env_nonempty(env, "HOME"),
    }
}

pub fn home_for(os: HostOs, env: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
    home_optional_for(os, env).unwrap_or_else(|| match os {
        HostOs::Windows => PathBuf::from("C:\\"),
        _ => PathBuf::from("/"),
    })
}

pub fn xdg_config_home_for(os: HostOs, env: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
    match os {
        HostOs::Windows => env_nonempty(env, "APPDATA")
            .unwrap_or_else(|| home_for(os, env).join("AppData").join("Roaming")),
        _ => {
            env_xdg_dir(env, "XDG_CONFIG_HOME").unwrap_or_else(|| home_for(os, env).join(".config"))
        }
    }
}

/// The platform's data directory (`XDG_DATA_HOME` or its platform fallback).
pub fn xdg_data_home_for(os: HostOs, env: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
    match os {
        HostOs::Windows => env_nonempty(env, "LOCALAPPDATA")
            .unwrap_or_else(|| home_for(os, env).join("AppData").join("Local")),
        _ => env_xdg_dir(env, "XDG_DATA_HOME")
            .unwrap_or_else(|| home_for(os, env).join(".local/share")),
    }
}

/// Whether `path` is absolute under `os`'s spelling rules, independent of the
/// platform the code is compiled for: a drive-qualified or UNC path on Windows,
/// a leading `/` elsewhere (the cross-platform path contract).
pub fn is_absolute_for(os: HostOs, path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    match os {
        HostOs::Windows => {
            matches!(bytes, [drive, b':', b'\\' | b'/', ..] if drive.is_ascii_alphabetic())
                || bytes.starts_with(br"\\")
        }
        _ => bytes.first() == Some(&b'/'),
    }
}

/// Environment variable the instance resolver sets to the selected instance's
/// state root. It outranks `XDG_STATE_HOME`, which the user's shell owns and may
/// re-export to another instance's root (THE-4034).
pub const THEGN_STATE_DIR_ENV: &str = "THEGN_STATE_DIR";

/// The state root: `THEGN_STATE_DIR` when it is a non-empty absolute path,
/// otherwise the platform state home (`XDG_STATE_HOME` and its fallbacks).
pub fn xdg_state_home_for(os: HostOs, env: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
    if let Some(dir) = env_nonempty(env, THEGN_STATE_DIR_ENV).filter(|dir| is_absolute_for(os, dir))
    {
        return dir;
    }
    match os {
        HostOs::Windows => env_nonempty(env, "LOCALAPPDATA")
            .unwrap_or_else(|| home_for(os, env).join("AppData").join("Local")),
        _ => env_xdg_dir(env, "XDG_STATE_HOME")
            .unwrap_or_else(|| home_for(os, env).join(".local/state")),
    }
}

/// Environment variable the instance resolver sets to a selected non-default
/// instance's cache root. It outranks the shell-owned `XDG_CACHE_HOME`.
pub const THEGN_CACHE_DIR_ENV: &str = "THEGN_CACHE_DIR";

/// Environment variable the instance resolver sets to a selected non-default
/// instance's data root. It outranks the shell-owned `XDG_DATA_HOME`.
pub const THEGN_DATA_DIR_ENV: &str = "THEGN_DATA_DIR";

/// The instance-owned root named by `key` when it is a non-empty path that is
/// absolute under `os`; `None` means "no instance selected here", and the caller
/// keeps its XDG/default resolution.
pub fn instance_root_for(
    os: HostOs,
    env: &dyn Fn(&str) -> Option<OsString>,
    key: &str,
) -> Option<PathBuf> {
    env_nonempty(env, key).filter(|dir| is_absolute_for(os, dir))
}

/// The selected instance's cache root (`THEGN_CACHE_DIR`), if any.
pub fn instance_cache_home() -> Option<PathBuf> {
    instance_root_for(host_os(), &env_os, THEGN_CACHE_DIR_ENV)
}

/// The selected instance's data root (`THEGN_DATA_DIR`), if any.
pub fn instance_data_home() -> Option<PathBuf> {
    instance_root_for(host_os(), &env_os, THEGN_DATA_DIR_ENV)
}

pub fn home() -> PathBuf {
    home_for(host_os(), &env_os)
}

/// The platform's home directory when set and non-empty, without the fallback
/// [`home`] uses for missing configuration roots.
pub fn home_optional() -> Option<PathBuf> {
    home_optional_for(host_os(), &env_os)
}

pub fn xdg_config_home() -> PathBuf {
    xdg_config_home_for(host_os(), &env_os)
}

pub fn xdg_state_home() -> PathBuf {
    xdg_state_home_for(host_os(), &env_os)
}

/// Environment variable that relocates thegn's own config directory.
pub const THEGN_CONFIG_DIR_ENV: &str = "THEGN_CONFIG_DIR";

/// Pure form of [`thegn_config_dir`]: `THEGN_CONFIG_DIR` when it is a
/// non-empty absolute path, otherwise `<config home>/thegn`.
pub fn thegn_config_dir_for(os: HostOs, env: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
    env(THEGN_CONFIG_DIR_ENV)
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .unwrap_or_else(|| xdg_config_home_for(os, env).join("thegn"))
}

/// The `THEGN_CONFIG_DIR` value [`thegn_config_dir_for`] ignores because it
/// is relative (an empty value is ignored silently, so it is not returned).
pub fn ignored_thegn_config_dir_for(env: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    env(THEGN_CONFIG_DIR_ENV)
        .map(PathBuf::from)
        .filter(|dir| !dir.as_os_str().is_empty() && !dir.is_absolute())
}

/// thegn's own config directory: the one that holds `config.toml`, `themes/`,
/// `plugins/`, `secrets/` and `profiles/`. Defaults to `<config home>/thegn`.
///
/// `THEGN_CONFIG_DIR` (an absolute path) moves it, so a second instance (a dev
/// build beside the stable one) can keep its own config without changing
/// `XDG_CONFIG_HOME`, which would also move git and terminal-emulator config
/// for the whole process tree. Pair it with `XDG_STATE_HOME`,
/// `XDG_RUNTIME_DIR` and `THEGN_DIR` to separate the instance completely. A
/// relative or empty value is ignored; a relative one logs a warning once.
pub fn thegn_config_dir() -> PathBuf {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if let Some(ignored) = ignored_thegn_config_dir_for(&env_os)
        && !WARNED.swap(true, Ordering::Relaxed)
    {
        tracing::warn!(
            value = %ignored.display(),
            "{THEGN_CONFIG_DIR_ENV} is not an absolute path; ignoring it"
        );
    }
    thegn_config_dir_for(host_os(), &env_os)
}

/// thegn's own home — config, worktrees, cache, activity all live under here
/// (`~/.thegn`). `THEGN_DIR` relocates it so a dev/test instance can run on
/// a fully separate root (its own cache, config and worktrees) without touching
/// your daily-driver thegn. Pair it with `XDG_STATE_HOME` to also isolate the
/// DB (see `just start-term`).
pub fn thegn_dir() -> PathBuf {
    thegn_dir_for(host_os(), &env_os)
}

/// Pure form of [`thegn_dir`]: a non-empty `THEGN_DIR`, otherwise `<home>/.thegn`.
pub fn thegn_dir_for(os: HostOs, env: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
    env_nonempty(env, "THEGN_DIR").unwrap_or_else(|| home_for(os, env).join(".thegn"))
}

/// Expand a leading `~` to `$HOME` (config values may contain it literally).
pub fn expand_tilde(p: &str) -> String {
    expand_tilde_in(p, &home())
}

/// Pure form of [`expand_tilde`]: expand a leading `~` / `~/` against `home`.
/// `~user/x` and absolute paths are returned unchanged.
pub fn expand_tilde_in(p: &str, home: &Path) -> String {
    expand_tilde_path_in(p, home).to_string_lossy().into_owned()
}

/// Path form of [`expand_tilde`], for callers that create the directory: the
/// home prefix is kept as raw OS bytes (a non-UTF-8 `$HOME` stays exact) and
/// never handed a value that `Path::join` would read as an absolute path.
pub fn expand_tilde_path(p: &str) -> PathBuf {
    expand_tilde_path_in(p, &home())
}

/// Pure form of [`expand_tilde_path`]: `~` and `~/` resolve beneath `home`,
/// so `~//x` is `$HOME/x` rather than the absolute `/x` that
/// `home.join("/x")` would select. Separators after the `~/` are collapsed.
/// `~user/x` and absolute paths are returned unchanged.
pub fn expand_tilde_path_in(p: &str, home: &Path) -> PathBuf {
    if p == "~" {
        home.to_path_buf()
    } else if let Some(rest) = p.strip_prefix("~/") {
        match rest.trim_start_matches(std::path::is_separator) {
            "" => home.to_path_buf(),
            rest => home.join(rest),
        }
    } else {
        PathBuf::from(p)
    }
}

#[cfg(test)]
mod expand_tilde_in_tests {
    use super::{expand_tilde_in, expand_tilde_path_in};
    use std::path::Path;

    #[test]
    fn expands_bare_and_slash_forms_only() {
        let h = Path::new("/acct");
        assert_eq!(expand_tilde_in("~", h), "/acct");
        assert_eq!(expand_tilde_in("~/x/y", h), "/acct/x/y");
        assert_eq!(expand_tilde_in("~user/x", h), "~user/x");
        assert_eq!(expand_tilde_in("/abs/~/x", h), "/abs/~/x");
    }

    #[test]
    fn repeated_separators_stay_beneath_home() {
        // `home.join(rest)` with rest = "/casts" replaces the home prefix on
        // Unix, escaping to the filesystem root instead of `$HOME/casts`.
        let h = Path::new("/acct");
        assert_eq!(
            expand_tilde_path_in("~//casts", h),
            Path::new("/acct/casts")
        );
        assert_eq!(expand_tilde_path_in("~///x/y", h), Path::new("/acct/x/y"));
        assert_eq!(expand_tilde_path_in("~/x/y", h), Path::new("/acct/x/y"));
    }

    #[cfg(unix)]
    #[test]
    fn keeps_a_non_utf8_home_exact() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        // `to_string_lossy` would fold 0xff to U+FFFD, naming a different
        // directory than the one the caller meant to record into.
        let home = Path::new(OsStr::from_bytes(b"/acct/\xff"));
        assert!(home.to_str().is_none(), "precondition: home is not UTF-8");
        assert_eq!(expand_tilde_path_in("~/casts", home), home.join("casts"));
    }
}

/// `(inode, ctime in ns)` of a stat result: the part of a change fingerprint that
/// survives a same-size, same-mtime rewrite (an atomic rename-over gets a new
/// inode; an in-place edit moves ctime even when mtime was reset). `(0, 0)` where
/// the platform has no such notion, which only weakens a stamp to mtime+len.
pub fn meta_identity(meta: &std::fs::Metadata) -> (u64, i64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (
            meta.ino(),
            meta.ctime()
                .saturating_mul(1_000_000_000)
                .saturating_add(meta.ctime_nsec()),
        )
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        (0, 0)
    }
}

/// lowercase, non-alnum -> '-', collapse repeats, trim.
/// A filesystem IDENTITY for `path`: two spellings of the same file (symlink,
/// bind mount, `/tmp` vs `/private/tmp`, a case-insensitive mount) share it,
/// two different files never do. `None` when the path cannot be stat'd.
///
/// Canonical paths are not enough: a bind mount resolves to a different
/// canonical path for the same inode, so identity has to come from the
/// filesystem. Unix uses `(st_dev, st_ino)`; Windows uses the volume serial
/// number and full 128-bit file ID from `GetFileInformationByHandleEx`, so a file
/// replaced in place (for example a state DB restored from backup) gets a new
/// identity. Elsewhere, or when the handle query fails, the canonical path is
/// the best available approximation.
pub fn file_identity(path: &std::path::Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path).ok()?;
        Some(format!("{:x}:{:x}", meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        #[cfg(windows)]
        if let Some(identity) = windows_file_identity(path) {
            return Some(identity);
        }
        Some(
            std::fs::canonicalize(path)
                .ok()?
                .to_string_lossy()
                .into_owned(),
        )
    }
}

/// `(device, inode)` of the entry at `path` itself: unlike [`file_identity`],
/// a symlink is not followed. `None` when nothing is there. Where std exposes no
/// inode (non-Unix) this reports presence only.
pub fn link_identity(path: &std::path::Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(path).ok()?;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        std::fs::symlink_metadata(path).ok().map(|_| (0, 0))
    }
}

/// Volume serial number plus full file ID of `path` (file or directory).
#[cfg(windows)]
fn windows_file_identity(path: &std::path::Path) -> Option<String> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
    // Metadata-only access (no read/write rights) with backup semantics so
    // directories open too; std's default share mode never blocks others.
    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    windows_handle_file_identity(&file).ok()
}

/// Volume serial number plus full file ID from a live Windows handle.
#[cfg(windows)]
fn windows_handle_file_identity(file: &std::fs::File) -> std::io::Result<String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ID_INFO, FileIdInfo, GetFileInformationByHandleEx,
    };
    let mut info = std::mem::MaybeUninit::<FILE_ID_INFO>::uninit();
    // SAFETY: `file` owns a live kernel handle and `info` is valid output
    // storage for the fixed-size Win32 structure.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            info.as_mut_ptr().cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the call above initialized all fields on success.
    let info = unsafe { info.assume_init() };
    Ok(format!(
        "{:x}:{:02x?}",
        info.VolumeSerialNumber, info.FileId.Identifier
    ))
}

/// Return a filesystem identity suitable for memoizing schema verification.
/// A path-only fallback is useful to callers that group filesystem paths, but
/// cannot prove that a database was not replaced in place.
pub(crate) fn file_identity_for_memo(path: &std::path::Path) -> Option<String> {
    #[cfg(unix)]
    {
        file_identity(path)
    }
    #[cfg(windows)]
    {
        windows_file_identity(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

/// Describe why a configuration source's observed metadata is not a regular
/// file. Keeping the platform-specific file-type vocabulary here avoids
/// adding platform branches to the configuration module.
pub(crate) fn config_source_kind(metadata: &std::fs::Metadata) -> &'static str {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        let kind = metadata.file_type();
        if kind.is_fifo() {
            return "a FIFO";
        }
        if kind.is_socket() {
            return "a socket";
        }
        if kind.is_char_device() {
            return "a character device";
        }
        if kind.is_block_device() {
            return "a block device";
        }
    }
    if metadata.is_dir() {
        "a directory"
    } else {
        "a non-regular file"
    }
}

/// Lowercase hex of `bytes` — the form `format!("{:x}", digest)` produced before digest 0.11, whose output type
/// (a hybrid-array `Array`) no longer implements `LowerHex`. Use for every digest/hash rendered as hex.
pub fn hex_lower(bytes: impl AsRef<[u8]>) -> String {
    use std::fmt::Write as _;
    let bytes = bytes.as_ref();
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}"); // writing to a String cannot fail
    }
    out
}

pub fn slugify(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_dash = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

/// Build an ASCII SQLite URI without letting path `?`, `#`, or `%` bytes turn
/// into URI syntax. Unix paths retain non-UTF-8 bytes; Windows paths use `/`
/// separators, which SQLite accepts in file URIs.
pub(crate) fn immutable_sqlite_uri(path: &std::path::Path) -> String {
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    };
    #[cfg(not(unix))]
    let bytes = path.to_string_lossy().replace('\\', "/").into_bytes();

    let mut uri = String::with_capacity(bytes.len() + 24);
    uri.push_str("file:");
    for byte in bytes {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b':' | b'-' | b'.' | b'_' | b'~') {
            uri.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            write!(uri, "%{byte:02X}").expect("writing to a String cannot fail");
        }
    }
    uri.push_str("?immutable=1");
    uri
}

/// Capture a bounded Git stdout stream for identity probes. The identity seam
/// cannot use the lossy `git_out` helper, and a malformed repository must not
/// be able to make a probe allocate without limit. Stderr is intentionally
/// redirected away: callers only use the typed probe result, not unbounded Git
/// diagnostics.
#[track_caller]
pub(crate) fn git_stdout_bounded(
    dir: &Path,
    args: &[&str],
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if max_bytes == 0 {
        return Err("git identity probe has an invalid output bound".into());
    }
    let caller = std::panic::Location::caller();
    let deadline = git_stdout_deadline(args);
    let lane = if args == WORKTREE_LIST_Z {
        worktree_list_capture_lane()
    } else {
        identity_lane()
    };
    // The command is built (and counted by `git_cmd_inner`) only after the
    // capture lane admits it, so a capacity refusal records no spawn.
    bounded_stdout(max_bytes, deadline, lane, || {
        let mut command = git_cmd_with_args_at(dir, args, caller);
        command.stdout(Stdio::piped()).stderr(Stdio::null());
        command
    })
}

fn git_stdout_deadline(args: &[&str]) -> Duration {
    if args == WORKTREE_LIST_Z {
        crate::git_run::READ_DEADLINE
    } else {
        crate::git_run::IDENTITY_DEADLINE
    }
}

/// Identity probes run under `thegn_proc::run`, in their own process group,
/// with a byte cap and a hard deadline.
/// Concurrent identity probes allowed per process. Each slot bounds one short
/// `git rev-parse`-class child and its captured output, so a pathological
/// repository cannot serialize ordinary work. Acquisition waits for a slot
/// (see [`IDENTITY_CAPTURE_WAIT`]) instead of failing instantly.
const IDENTITY_CAPTURE_SLOTS: usize = 16;

/// How long an acquisition waits for a slot before refusing. Each capture is
/// itself deadline-bounded (2s), so a full lane drains quickly; waiting past
/// this means the lane is genuinely wedged.
const IDENTITY_CAPTURE_WAIT: Duration = Duration::from_secs(10);

/// How long a slot whose child/reader ownership became UNKNOWN stays withheld
/// before it is reclaimed. Such a slot is accounted separately from live work:
/// a leak degrades throughput for this long and can never brick the lane.
const IDENTITY_CAPTURE_LEAK_RETENTION: Duration = Duration::from_secs(60);

/// A fixed-capacity capture lane. Production uses the one process-wide lane
/// ([`identity_lane`]); tests construct their own so the shared lane is never
/// the thing under assertion (a libtest process runs tests in one address
/// space, so asserting on the global lane fails whenever a sibling identity
/// test holds a slot — exactly what `cargo llvm-cov -p thegn-core --lib` does).
pub(crate) struct IdentityCaptureLane {
    slots: usize,
    state: Mutex<IdentityLaneState>,
    released: Condvar,
}

#[derive(Default)]
struct IdentityLaneState {
    in_flight: usize,
    /// Reclaim deadlines for slots withheld by unknown ownership.
    withheld: Vec<Instant>,
}

impl IdentityCaptureLane {
    pub(crate) const fn new(slots: usize) -> Self {
        Self {
            slots,
            state: Mutex::new(IdentityLaneState {
                in_flight: 0,
                withheld: Vec::new(),
            }),
            released: Condvar::new(),
        }
    }

    fn acquire(&'static self, wait: Duration) -> Result<Arc<IdentityCaptureBudget>, String> {
        let deadline = Instant::now() + wait;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            let now = Instant::now();
            state.withheld.retain(|until| *until > now);
            if state.in_flight + state.withheld.len() < self.slots {
                state.in_flight += 1;
                return Ok(Arc::new(IdentityCaptureBudget {
                    lane: self,
                    withhold: AtomicBool::new(false),
                }));
            }
            let remaining = deadline.saturating_duration_since(now);
            if remaining.is_zero() {
                return Err(
                    "git identity capture capacity is held by unfinished children; retry later"
                        .to_string(),
                );
            }
            // A withheld slot is reclaimed by time, not by a release, so never
            // block past its deadline.
            let nap = state
                .withheld
                .iter()
                .map(|until| until.saturating_duration_since(now))
                .min()
                .map_or(remaining, |until| until.min(remaining));
            let (next, _) = self
                .released
                .wait_timeout(state, nap)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state = next;
        }
    }

    fn release(&self, withhold: bool) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.in_flight = state.in_flight.saturating_sub(1);
        if withhold {
            state
                .withheld
                .push(Instant::now() + IDENTITY_CAPTURE_LEAK_RETENTION);
        }
        drop(state);
        self.released.notify_one();
    }
}

fn identity_lane() -> &'static IdentityCaptureLane {
    static LANE: IdentityCaptureLane = IdentityCaptureLane::new(IDENTITY_CAPTURE_SLOTS);
    &LANE
}

fn worktree_list_capture_lane() -> &'static IdentityCaptureLane {
    static LANE: IdentityCaptureLane = IdentityCaptureLane::new(IDENTITY_CAPTURE_SLOTS);
    &LANE
}

pub(crate) struct IdentityCaptureBudget {
    lane: &'static IdentityCaptureLane,
    withhold: AtomicBool,
}

impl IdentityCaptureBudget {
    /// Ownership of this capture's child or pipe is unknown: its slot is
    /// withheld for [`IDENTITY_CAPTURE_LEAK_RETENTION`] rather than released
    /// immediately (a descendant may still hold the pipe) or held forever (two
    /// such events used to wedge every probe in the process until restart).
    fn withhold_slot(&self) {
        self.withhold.store(true, Ordering::Release);
    }
}

impl Drop for IdentityCaptureBudget {
    fn drop(&mut self) {
        self.lane.release(self.withhold.load(Ordering::Acquire));
    }
}

/// Hard wall-clock bound of one identity probe.
fn bounded_stdout(
    max_bytes: usize,
    deadline: Duration,
    lane: &'static IdentityCaptureLane,
    build: impl FnOnce() -> Command,
) -> Result<Vec<u8>, String> {
    bounded_stdout_with(max_bytes, deadline, lane, build)
}

fn bounded_stdout_with(
    max_bytes: usize,
    deadline: Duration,
    lane: &'static IdentityCaptureLane,
    build: impl FnOnce() -> Command,
) -> Result<Vec<u8>, String> {
    let budget = lane.acquire(IDENTITY_CAPTURE_WAIT)?;
    let mut command = build();
    let limits = thegn_proc::Limits {
        stdout: thegn_proc::Stream::HeadOrFail { cap: max_bytes },
        stderr: thegn_proc::Stream::Null,
        reader_grace: Duration::from_millis(100),
        ..thegn_proc::Limits::silent(deadline)
    };
    let cancel = AtomicBool::new(false);
    let run = thegn_proc::run(&mut command, &limits, &cancel);
    let run = match &run.end {
        thegn_proc::End::Spawn(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && Path::new(command.get_program()).is_absolute()
                && Path::new(command.get_program())
                    .file_name()
                    .is_some_and(|name| name == "git") =>
        {
            command = with_program(&command, fresh_git_program());
            thegn_proc::run(&mut command, &limits, &cancel)
        }
        _ => run,
    };
    let (result, withhold) = identity_outcome(run);
    if withhold {
        budget.withhold_slot();
    }
    result
}

/// Map a finished run to the probe result and whether its lane slot must be
/// withheld. FAIL CLOSED: only a drained group, EOF'd stdout and a reaped zero
/// exit is `Ok`.
fn identity_outcome(run: thegn_proc::Run) -> (Result<Vec<u8>, String>, bool) {
    use thegn_proc::{End, GroupState, Leader};
    let thegn_proc::Run {
        end,
        group,
        leader,
        stdout,
        ..
    } = run;
    let spawned = !matches!(&end, End::Spawn(_));
    let withhold = spawned
        && (matches!(group, GroupState::Survivors | GroupState::Unknown)
            || matches!(&leader, Leader::Detached | Leader::ReapFailed(_)));
    let result = match end {
        End::Spawn(error) => Err(error.to_string()),
        End::OutputLimit(_) => Err("git identity probe output exceeded its bound".to_string()),
        End::TimedOut => Err("git identity probe exceeded its time bound".to_string()),
        End::Cancelled => Err("git identity probe was cancelled".to_string()),
        End::Supervise(error) => Err(format!(
            "git identity probe could not be supervised: {error}"
        )),
        End::LeaderExited => match leader {
            Leader::Reaped(status) if !status.success() => Err(format!("git exited with {status}")),
            Leader::Reaped(_) if group == GroupState::Drained && stdout.eof => Ok(stdout.bytes),
            Leader::Reaped(_) if group == GroupState::Drained && !stdout.eof => {
                Err("git identity probe left an open pipe behind".to_string())
            }
            Leader::Reaped(_) => Err(
                "git identity probe stdout reader exceeded its time bound; descendants remained"
                    .to_string(),
            ),
            _ => Err("git identity probe leader was not reaped".to_string()),
        },
    };
    (result, withhold)
}

/// Why a native path could not be captured within a caller's byte bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativePathError {
    /// The native path representation exceeds the requested bound.
    TooLong,
    /// This platform has no supported native byte representation.
    #[allow(
        dead_code,
        reason = "constructed only on targets that are neither unix nor windows"
    )]
    Unsupported,
}

/// Capture the platform representation only after checking its borrowed size.
/// This keeps a hostile path from forcing an allocation before the identity
/// bound has been established.
pub fn native_path_bytes_bounded(
    path: &Path,
    max_bytes: usize,
) -> Result<Vec<u8>, NativePathError> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = path.as_os_str().as_bytes();
        if bytes.len() > max_bytes {
            return Err(NativePathError::TooLong);
        }
        Ok(bytes.to_vec())
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let max_units = max_bytes / 2;
        let unit_count = path.as_os_str().encode_wide().take(max_units + 1).count();
        if unit_count > max_units {
            return Err(NativePathError::TooLong);
        }
        Ok(path
            .as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<u8>>())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let text = path.to_str().ok_or(NativePathError::Unsupported)?;
        if text.len() > max_bytes {
            return Err(NativePathError::TooLong);
        }
        Ok(text.as_bytes().to_vec())
    }
}

/// An opened Git administrative directory and its exact instance stamp.
/// Keeping the handle alive across the inspection closes the path-swap window;
/// the creation identity is read from that same handle before it is released.
pub struct GitAdminInstanceStamp {
    _handle: same_file::Handle,
    bytes: Vec<u8>,
}

impl GitAdminInstanceStamp {
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Capture the OS identity of a Git administrative directory. The resulting
/// bytes remain an inspection proof owned by the Git adapter; callers must not
/// manufacture a generation from random bytes. `Metadata::created` is read
/// from the same opened handle as the object identity and is required: device
/// plus inode/file-index alone identifies an object only while it is held and
/// can be reused after delete/recreate. Platforms/filesystems without a
/// creation identity fail closed.
pub fn git_admin_instance_stamp(path: &Path) -> Option<GitAdminInstanceStamp> {
    use std::hash::{Hash as _, Hasher as _};

    let handle = same_file::Handle::from_path(path).ok()?;
    let created = handle.as_file().metadata().ok()?.created().ok()?;
    let since_epoch = created.duration_since(UNIX_EPOCH).ok()?;
    let mut hasher = IdentityStampHasher::default();
    hasher.write(b"thegn/git-admin-instance-v2");
    std::hash::Hash::hash(&handle, &mut hasher);
    since_epoch.as_secs().hash(&mut hasher);
    since_epoch.subsec_nanos().hash(&mut hasher);
    (!hasher.bytes.is_empty()).then_some(GitAdminInstanceStamp {
        _handle: handle,
        bytes: hasher.bytes,
    })
}

/// Capture a persistent physical instance identifier for an opened directory.
/// Requires a creation timestamp and fails closed on filesystems that cannot
/// supply one; callers should keep the returned handle alive through probes.
pub fn directory_instance_stamp(path: &Path) -> Option<GitAdminInstanceStamp> {
    git_admin_instance_stamp(path)
}

#[derive(Default)]
struct IdentityStampHasher {
    bytes: Vec<u8>,
}

impl std::hash::Hasher for IdentityStampHasher {
    fn finish(&self) -> u64 {
        0
    }

    fn write(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
    }

    fn write_u32(&mut self, value: u32) {
        self.bytes.extend_from_slice(&value.to_be_bytes());
    }

    fn write_u64(&mut self, value: u64) {
        self.bytes.extend_from_slice(&value.to_be_bytes());
    }
}

/// Convert raw native path bytes to a native path without using lossy UTF-8
/// conversion. On Unix the bytes are the filesystem's own path bytes; on
/// non-Unix targets they must be UTF-8 (Git and SQLite both emit UTF-8 there).
pub(crate) fn path_from_native_bytes(bytes: &[u8]) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec())))
    }
    #[cfg(not(unix))]
    {
        String::from_utf8(bytes.to_vec()).ok().map(PathBuf::from)
    }
}

/// Convert Git's bounded path output to a native path without using lossy
/// UTF-8 conversion. Git emits UTF-8 on Windows; the native representation is
/// captured by [`native_path_bytes_bounded`] after that conversion.
pub(crate) fn path_from_git_bytes(bytes: &[u8]) -> Option<PathBuf> {
    path_from_native_bytes(bytes)
}

/// A short, STABLE alphanumeric digest of a string — deterministic across runs,
/// processes, platforms, and Rust versions (unlike `DefaultHasher`, whose output
/// is explicitly not stable). Used to give per-worktree sandbox names a
/// collision-defusing suffix derived from the worktree's full path, so two
/// worktrees whose human-readable parts (repo + branch) coincide still map to
/// distinct sandboxes. FNV-1a 64-bit → fixed `len` base36 chars (36^6 ≈ 2.2e9 of
/// space at the default length — ample for disambiguating worktrees).
pub fn short_hash(s: &str, len: usize) -> String {
    short_hash_bytes(s.as_bytes(), len)
}

/// [`short_hash`] of a path. A UTF-8 path hashes exactly as its string does, so
/// existing digests are unchanged. A path that is not UTF-8 hashes its native
/// bytes behind a NUL prefix instead of its lossy rendering: two such
/// paths that differ only in invalid bytes stay distinct, and the prefix keeps
/// the input from matching any UTF-8 path (a real path never contains NUL).
pub fn path_short_hash(path: &Path, len: usize) -> String {
    match path.to_str() {
        Some(text) => short_hash(text, len),
        None => {
            let raw = native_path_bytes_bounded(path, 1024 * 1024)
                .unwrap_or_else(|_| path.as_os_str().as_encoded_bytes().to_vec());
            let mut input = Vec::with_capacity(raw.len() + 1);
            input.push(0);
            input.extend_from_slice(&raw);
            short_hash_bytes(&input, len)
        }
    }
}

fn short_hash_bytes(bytes: &[u8], len: usize) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325; // FNV offset basis
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3); // FNV prime
    }
    const ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut buf = vec![b'0'; len.max(1)];
    for slot in buf.iter_mut().rev() {
        *slot = ALPHABET[(h % 36) as usize];
        h /= 36;
    }
    String::from_utf8(buf).unwrap()
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| crate::time_policy::saturating_i64(u128::from(d.as_secs())))
        .unwrap_or(0)
}

/// Unix epoch in **milliseconds**.
///
/// The `_ms` half of [`now`]. Columns named `*_at_ms` want this one; feeding
/// them [`now`] stores a seconds value three orders of magnitude too small,
/// which reads back as a timestamp in 1970 (and an age of ~20000 days).
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| crate::time_policy::saturating_i64(d.as_millis()))
        .unwrap_or(0)
}

/// Compact age of a span in SECONDS: `45s` / `3m` / `2h` / `5d` (floor division at 60 / 3600 / 86400). A negative span (clock
/// skew, a stamp from the future) reads `0s`. Pure: the caller supplies the span, so tests can use fixed times.
pub fn age_secs(diff: i64) -> String {
    let diff = diff.max(0);
    if diff < 60 {
        format!("{diff}s")
    } else if diff < 3600 {
        format!("{}m", diff / 60)
    } else if diff < 86400 {
        format!("{}h", diff / 3600)
    } else {
        format!("{}d", diff / 86400)
    }
}

/// [`age_secs`] of the span between two epoch-seconds values. Saturating, so extreme inputs cannot overflow.
pub fn age_since(now: i64, then: i64) -> String {
    age_secs(now.saturating_sub(then))
}

/// Human-friendly age from an epoch-seconds value (e.g. 2h, 3d, 10m, 5s).
pub fn age(then: i64) -> String {
    age_since(now(), then)
}

/// `just now` below `just_now_below` seconds, else `<age_secs> ago` (`5m ago`). The floor is the only thing the
/// "ago" call sites disagree on (weather uses 60, the disk tab 5).
pub fn age_ago_secs(diff: i64, just_now_below: i64) -> String {
    let diff = diff.max(0);
    if diff < just_now_below {
        "just now".to_string()
    } else {
        format!("{} ago", age_secs(diff))
    }
}

static HAVE_CACHE: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();

fn have_cache() -> &'static Mutex<HashMap<String, Option<String>>> {
    HAVE_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cached_have<F>(cache: &Mutex<HashMap<String, Option<String>>>, cmd: &str, probe: F) -> bool
where
    F: FnOnce(&str) -> Option<String>,
{
    let cached = cache
        .lock()
        .unwrap_or_else(|poisoned| {
            // best-effort: a poisoned probe cache must not bring down a launch;
            // its positive entries remain safe to use after the panic.
            poisoned.into_inner()
        })
        .get(cmd)
        .is_some_and(Option::is_some);
    if cached {
        return true;
    }

    let found = probe(cmd);
    let present = found.is_some();
    if present {
        cache
            .lock()
            .unwrap_or_else(|poisoned| {
                // best-effort: recover the cache lock so a probe remains a
                // non-fatal optimization even after an unrelated panic.
                poisoned.into_inner()
            })
            .insert(cmd.to_owned(), found);
    }
    present
}

/// Return whether `cmd` is present on `PATH`.
///
/// Positive probes are stable for this process, while misses are deliberately
/// re-probed: a live pane can install a tool with `nix develop` or `cargo
/// install`, and the next lookup should discover it. `which_path` itself stays
/// uncached because callers that need the path must observe current `PATH`.
pub fn have(cmd: &str) -> bool {
    cached_have(have_cache(), cmd, which_path)
}

/// Return the absolute path of `cmd` found on `PATH`, or `None` if not found.
///
/// Like `execvp`, a non-executable file of that name earlier on `PATH` is
/// skipped (Unix): reporting it would name a program nobody can run and hide
/// the real one further down.
///
/// Lossy for display and string-typed callers; anything that spawns the
/// result should use [`which_pathbuf`], which keeps a non-UTF-8 `PATH`
/// directory intact.
pub fn which_path(cmd: &str) -> Option<String> {
    which_pathbuf(cmd).map(|path| path.to_string_lossy().into_owned())
}

/// Return the path of `cmd` found on `PATH` without any lossy conversion.
///
/// On Windows the bare name is not itself executable, so each `PATHEXT`
/// extension is tried per directory (see [`executable_file_names`]).
pub fn which_pathbuf(cmd: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    let pathext = std::env::var_os("PATHEXT");
    let names = executable_file_names(cmd, host_os() == HostOs::Windows, pathext.as_deref());
    which_in_by_from(&paths, &names, is_executable_file, || {
        std::env::current_dir().ok()
    })
}

/// `which_in_by` with a relative hit anchored at the current directory.
///
/// The current directory is consulted only for a relative hit: thegn's own
/// working directory can be a worktree that was since removed, and that must
/// not make a lookup through absolute `PATH` entries fail. A relative hit with
/// no readable current directory is `None`, since it names nothing reliable.
fn which_in_by_from(
    paths: &std::ffi::OsStr,
    names: &[OsString],
    usable: impl Fn(&Path) -> bool,
    cwd: impl FnOnce() -> Option<PathBuf>,
) -> Option<PathBuf> {
    let path = which_in_by(paths, names, usable)?;
    if path.is_absolute() {
        Some(path)
    } else {
        cwd().map(|cwd| cwd.join(path))
    }
}

/// Pure form of [`which_path`] over an explicit `PATH` value.
#[cfg(test)]
fn which_path_in(cmd: &str, paths: &std::ffi::OsStr) -> Option<String> {
    which_in_by(paths, &[OsString::from(cmd)], is_executable_file)
        .map(|path| path.to_string_lossy().into_owned())
}

/// First `<dir>/<name>` that is a file, directory-major like the OS search.
#[cfg(test)]
fn which_in(paths: &std::ffi::OsStr, names: &[OsString]) -> Option<PathBuf> {
    which_in_by(paths, names, |path| path.is_file())
}

/// First `<dir>/<name>` accepted by `usable`, directory-major like the OS
/// search. Like `execvp`, a non-executable file of that name earlier on
/// `PATH` is skipped (Unix) when `usable` is [`is_executable_file`].
fn which_in_by(
    paths: &std::ffi::OsStr,
    names: &[OsString],
    usable: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    std::env::split_paths(paths).find_map(|dir| {
        names
            .iter()
            .map(|name| dir.join(name))
            .find(|path| usable(path))
    })
}

/// `PATHEXT` used when Windows leaves it unset.
const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

/// The file names a `PATH` lookup of `cmd` tests in each directory, in order.
///
/// Off Windows this is `cmd` alone. On Windows it is `cmd` with each `PATHEXT`
/// extension appended (npm installs `devcontainer.cmd`; the extensionless
/// sibling is a POSIX shell shim Windows cannot spawn), preceded by `cmd`
/// itself only when it already carries an extension. Every `PATH` lookup that
/// must agree on one executable (the devcontainer probe cache key and the
/// launch path) derives its candidates here.
pub fn executable_file_names(
    cmd: &str,
    windows: bool,
    pathext: Option<&std::ffi::OsStr>,
) -> Vec<OsString> {
    if !windows {
        return vec![OsString::from(cmd)];
    }
    let mut names = Vec::new();
    if Path::new(cmd).extension().is_some() {
        names.push(OsString::from(cmd));
    }
    let pathext = pathext
        .and_then(|value| value.to_str())
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(DEFAULT_PATHEXT);
    for ext in pathext
        .split(';')
        .map(str::trim)
        .filter(|ext| !ext.is_empty())
    {
        let mut name = OsString::from(cmd);
        name.push(ext);
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// Whether `path` is a regular file this process may execute (Unix: the
/// effective-credential `X_OK` check `PATH` lookups use).
pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: `path` is a live NUL-terminated pathname; faccessat only
        // checks execute access using the current process's effective creds.
        unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS) == 0 }
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// The repo-targeting env vars git exports into hook/child environments. Left
/// in place they silently retarget any plain `git` invocation at the OUTER
/// repo — the cause of the `core.worktree` pollution where an agent's
/// `git worktree add`, run with an inherited GIT_DIR/GIT_WORK_TREE, wrote a
/// stray `core.worktree` into the shared main `.git/config` and made every
/// subsequent read target the wrong tree. Scrubbed both per-invocation
/// ([`git_cmd`]) and process-wide at startup ([`scrub_git_env`]).
pub const GIT_ENV_VARS: [&str; 7] = [
    "GIT_DIR",
    "GIT_INDEX_FILE",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
];

/// Remove every repo-targeting git env var from the CURRENT process, so neither
/// our own git calls nor anything we spawn (pane shells, agents, sandboxes,
/// hooks) inherits a poisoned GIT_DIR/GIT_WORK_TREE. thegn always targets
/// git explicitly with `-C <dir>`, so it never needs an ambient GIT_DIR.
///
/// MUST be called at the very top of `main`, before the tokio runtime (or any
/// other thread) starts: mutating the environment is unsound while other
/// threads may be reading it.
///
/// # Safety
/// Single-threaded-startup invariant as above; `std::env::remove_var` is
/// `unsafe` under edition 2024 for exactly that reason.
pub fn scrub_git_env() {
    for var in GIT_ENV_VARS {
        unsafe { std::env::remove_var(var) };
    }
}

/// Exact env-var names carried from thegn's own process into a freshly
/// spawned pane. This is the *allowlist* half of the clear-then-allowlist pane
/// env firewall ([`crate`] consumers call [`host_base_env`]): a pane starts from
/// an EMPTY environment seeded only with these infrastructure vars, then the
/// caller layers the pane's identity (env-bundle / profile / agent env) on top.
///
/// Credential-shaped vars the launching shell exported (`GH_TOKEN`,
/// `ANTHROPIC_API_KEY`, `SSH_AUTH_SOCK`, `*_TOKEN`/`*_KEY`/`*_SECRET`/…) are
/// therefore NOT inherited by default — closing the "every pane sees every var
/// thegn inherited" leak that both env-bundles (AU) and process-profiles (H)
/// depend on. The list is generous on *infrastructure* (locale, terminal,
/// display) but carries no secrets; extra names are re-admitted via
/// [`set_host_env_allow_extra`].
pub const HOST_ENV_ALLOW_EXACT: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "PWD",
    "OLDPWD",
    "LANG",
    "LANGUAGE",
    "TERM",
    "COLORTERM",
    "TERMINFO",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "TZ",
    "TMPDIR",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "SSH_TTY",
    // Credential *config-dir* vars (they name a dir/file, not a secret value):
    // safe to carry so a pane inherits the active profile's git/gh/gpg identity
    // (or, on the default profile, the user's own). The secret token vars
    // (`GH_TOKEN`/`*_KEY`/…) are deliberately NOT here — they stay firewalled.
    "GIT_CONFIG_GLOBAL",
    "GH_CONFIG_DIR",
    "GNUPGHOME",
    "GIT_SSH_COMMAND",
    "GPG_TTY",
];

/// Prefix families admitted alongside [`HOST_ENV_ALLOW_EXACT`]:
/// - `LC_*` — locale categories.
/// - `XDG_*` — base-dir spec, incl. `XDG_RUNTIME_DIR` (rootless podman needs it).
/// - `DBUS_*` — the session bus a rootless container runtime talks to.
/// - `NIX_*` — dev-shell plumbing (`NIX_PATH`, `NIX_PROFILES`, …).
/// - `THEGN_*` — our own non-secret context markers (profile, sandbox flag).
///
/// A family match is not enough on its own: a credential-shaped name inside a
/// family (`THEGN_INBOX_SECRET`, the documented inbox HMAC key, or
/// `THEGN_SIGNING_KEY`) is dropped unless it is one of the instance-routing
/// variables in [`crate::instance::INSTANCE_VARS`], which panes deliberately
/// inherit. Exact names and explicit `extra` re-admits are unaffected.
pub const HOST_ENV_ALLOW_PREFIX: &[&str] = &["LC_", "XDG_", "DBUS_", "NIX_", "THEGN_"];

/// Whether a prefix family admits `key`: it must match a family, and a
/// credential-shaped name must be an instance-routing variable.
fn host_env_prefix_admits(key: &str) -> bool {
    HOST_ENV_ALLOW_PREFIX.iter().any(|p| key.starts_with(p))
        && (!host_env_credential_shaped(key) || crate::instance::INSTANCE_VARS.contains(&key))
}

/// Names that carry a secret value rather than infrastructure or a locator.
fn host_env_credential_shaped(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    [
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "CREDENTIAL",
        "PRIVATE_KEY",
    ]
    .iter()
    .any(|word| upper.contains(word))
        || ["_KEY", "_APIKEY", "_AUTH", "_PASS"]
            .iter()
            .any(|suffix| upper.ends_with(suffix))
}

/// Process-global extra allowlist (config `[sandbox] host_env_allow`), set once
/// at startup. Same write-once holder pattern as the render-time caps/palette:
/// read cheaply from every pane spawn without threading config through
/// `spawn_with_env`. Empty until set.
static HOST_ENV_ALLOW_EXTRA: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

/// Install the config-driven extra host-env allowlist. Idempotent-by-first-write
/// (`OnceLock`): call once at startup after config load. Later calls are no-ops.
pub fn set_host_env_allow_extra(extra: Vec<String>) {
    let _ = HOST_ENV_ALLOW_EXTRA.set(extra); // best-effort: first-set-wins: later calls are no-ops (see doc)
}

/// The configured extra host-env allowlist (empty if never set).
pub fn host_env_allow_extra() -> &'static [String] {
    HOST_ENV_ALLOW_EXTRA.get().map(Vec::as_slice).unwrap_or(&[])
}

/// Pure allowlist filter: keep only vars whose key is in
/// [`HOST_ENV_ALLOW_EXACT`], matches a [`HOST_ENV_ALLOW_PREFIX`] family, or is
/// explicitly re-admitted via `extra`. Order-preserving. The testable core of
/// the pane-env firewall (the I/O wrapper [`host_base_env`] just feeds it
/// `std::env::vars()`).
pub fn filter_host_env<I>(vars: I, extra: &[String]) -> Vec<(String, String)>
where
    I: IntoIterator<Item = (String, String)>,
{
    vars.into_iter()
        .filter(|(k, _)| {
            HOST_ENV_ALLOW_EXACT.contains(&k.as_str())
                || host_env_prefix_admits(k)
                || extra.iter().any(|e| e == k)
        })
        .collect()
}

/// OS-string counterpart to [`filter_host_env`] for child processes whose
/// allowlisted values may contain non-UTF-8 bytes.
pub fn filter_host_env_os<I>(vars: I, extra: &[String]) -> Vec<(OsString, OsString)>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    vars.into_iter()
        .filter(|(key, _)| {
            key.to_str().is_some_and(|key| {
                HOST_ENV_ALLOW_EXACT.contains(&key)
                    || host_env_prefix_admits(key)
                    || extra.iter().any(|allowed| allowed == key)
            })
        })
        .collect()
}

/// The current process environment filtered through [`filter_host_env`] with the
/// configured [`host_env_allow_extra`] — the seed env for a freshly spawned pane.
/// A handed-over secret passes the same filter, so only an explicit extra name
/// admits it.
pub fn host_base_env() -> Vec<(String, String)> {
    filter_host_env(
        std::env::vars().chain(crate::secret_env::vars()),
        host_env_allow_extra(),
    )
}

/// The marker Linux appends to `/proc/self/exe` once the running binary's inode
/// is unlinked — i.e. after a rebuild-in-place under a live process, which is
/// this repo's normal worktree-per-agent workflow.
const DELETED_EXE_MARKER: &str = " (deleted)";

/// Strip `DELETED_EXE_MARKER` from a raw `current_exe()` result, yielding the
/// path the binary occupied before it was replaced. `None` when unmarked.
///
/// `std::env::current_exe()` on Linux is a verbatim `readlink("/proc/self/exe")`
/// and keeps the marker, so the value is a path that does not exist: passing it
/// to `Command::new` fails with `ENOENT`, and `canonicalize` fails too. Pure —
/// the unit-test seam for [`self_exe_path`] / [`self_exe`].
pub fn strip_deleted_exe_marker(exe: &Path) -> Option<PathBuf> {
    // Compare native bytes, not UTF-8: a binary under a non-UTF-8 directory
    // still gets the marker appended, and `to_str` would miss it.
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        exe.as_os_str()
            .as_bytes()
            .strip_suffix(DELETED_EXE_MARKER.as_bytes())
            .map(|stripped| PathBuf::from(std::ffi::OsStr::from_bytes(stripped)))
    }
    #[cfg(not(unix))]
    {
        exe.to_str()
            .and_then(|s| s.strip_suffix(DELETED_EXE_MARKER))
            .map(PathBuf::from)
    }
}

/// Resolve a raw `current_exe()` result to an on-disk path, deciding existence
/// through `exists` so the branch table is testable without touching `/proc`.
fn resolve_exe_path(raw: Option<PathBuf>, exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let raw = raw?;
    if exists(&raw) {
        return Some(raw);
    }
    // Only trust the stripped path when something is actually there: a binary
    // genuinely named `foo (deleted)` would otherwise be rewritten out from
    // under the caller.
    strip_deleted_exe_marker(&raw).filter(|p| exists(p))
}

/// The filesystem path of the running binary, with Linux's `" (deleted)"`
/// marker resolved away. Use this for path *reasoning* — sibling lookup
/// (`.parent()`), `canonicalize`, comparison, display. `None` when the path
/// cannot be determined or no longer exists.
///
/// Not for spawning this build: after a rebuild-in-place the returned path is
/// the *replacement* binary, a different build. Use [`self_exe`] for that.
pub fn self_exe_path() -> Option<PathBuf> {
    resolve_exe_path(std::env::current_exe().ok(), |p| p.exists())
}

/// The path to pass to `Command::new` **in this process** to re-run this build.
///
/// After a rebuild-in-place `current_exe()` names a deleted file and every
/// self-spawn dies with `ENOENT` — how a live host stopped being able to start
/// its pane daemon at all (`[native exec failed: spawn pane daemon]`), which is
/// latent until something actually needs a respawn. On Linux the unlinked inode
/// is still reachable through `/proc/self/exe`, and exec'ing that keeps the
/// child on the *same build* as its parent. That matters more than merely
/// working: the on-disk replacement can carry a newer `db::SCHEMA_VERSION` or
/// control-wire shape, so respawning into it would pair an old host with a new
/// daemon over a shared database — the skew the schema lease then refuses.
///
/// **Only for a spawn this process performs.** `/proc/self/exe` is resolved by
/// whoever opens it, so the returned path is meaningless once it leaves here:
/// handed to another process — an env var like `THEGN_BIN`, an ssh
/// `ProxyCommand`, a persisted command template — it would name *that*
/// process's binary, and inside a PID-namespaced sandbox nothing at all. Use
/// [`self_exe_path`] / [`self_exe_str`] for anything another process resolves.
///
/// Off Linux (and if `/proc` is unavailable) this falls back to the replacement
/// binary, which is better than not spawning at all.
pub fn self_exe() -> Option<PathBuf> {
    let raw = std::env::current_exe().ok();
    #[cfg(target_os = "linux")]
    if raw
        .as_deref()
        .is_some_and(|p| !p.exists() && strip_deleted_exe_marker(p).is_some())
    {
        let proc_self_exe = PathBuf::from("/proc/self/exe");
        // The magic symlink resolves through to the open inode even when the
        // name is gone; `exists()` follows it and so still answers true.
        if proc_self_exe.exists() {
            return Some(proc_self_exe);
        }
    }
    resolve_exe_path(raw, |p| p.exists())
}

/// [`self_exe_path`] as a string, falling back to a bare `thegn` for `PATH`
/// lookup. The shape every site wants that hands thegn's own path to *another*
/// process to execute — so it is deliberately built on [`self_exe_path`] (a
/// real, externally-resolvable path) and never on [`self_exe`].
pub fn self_exe_str() -> String {
    self_exe_path()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "thegn".to_string())
}

/// Whether the running binary was replaced or deleted since launch — the
/// rebuild-in-place condition. Reported by `thegn doctor`, because every
/// downstream symptom (failed self-spawn, schema-lease refusal, a `THEGN_BIN`
/// no worker can execute) is otherwise attributed to the wrong subsystem.
pub fn self_exe_is_stale() -> bool {
    std::env::current_exe().is_ok_and(|p| !p.exists())
}

/// A `Command` for `program` detached from the compositor's controlling
/// terminal: null stdin/stdout/stderr + its own process group. An off-loop
/// helper that inherited the real tty (fd 0/1/2) and touched job control
/// (setsid / a backgrounding subshell) could push thegn into the terminal's
/// background process group — after which thegn's next tty write returns EIO
/// and the render loop tears down. With no fd on the tty and its own group, it
/// can't. Subprocess seam (cov_ignore), exercised by smoke.
pub fn detached(program: &str) -> Command {
    let mut c = Command::new(program);
    c.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // Unix: own process group, so job control can't drag thegn into the tty's
    // background group. Windows has no tty job control; the equivalent hygiene
    // is CREATE_NO_WINDOW so a helper never flashes (or attaches to) a console.
    #[cfg(unix)]
    c.process_group(0);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

/// The program [`git_cmd`] runs: `git` resolved against `PATH` once and
/// spawned by absolute path. A bare `git` makes every spawn walk `PATH` in the
/// child, one failed `execve` per entry ahead of git's (about 33 per spawn on
/// a Nix profile). The answer is re-resolved when `PATH` changes or the
/// resolved file disappears. Whenever the lookup could differ from the
/// child's own (a relative or empty `PATH` entry first, no git found, not
/// Unix), this is the bare `git` and the child searches as before.
fn git_program() -> std::ffi::OsString {
    #[cfg(unix)]
    {
        static RESOLVED: std::sync::OnceLock<std::ffi::OsString> = std::sync::OnceLock::new();
        RESOLVED
            .get_or_init(|| {
                let path = std::env::var_os("PATH").unwrap_or_default();
                resolve_git_program(&path)
            })
            .clone()
    }
    #[cfg(not(unix))]
    {
        std::ffi::OsString::from("git")
    }
}

/// Resolve Git again after a cached absolute executable vanished before spawn.
/// A copy of `command` that runs `program` instead, keeping its arguments,
/// environment overrides and working directory. `std::process::Command` has no
/// program setter; stdio is configured by `thegn_proc::run` on every run.
pub(crate) fn with_program(command: &Command, program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut fresh = Command::new(program);
    fresh.args(command.get_args());
    for (key, value) in command.get_envs() {
        match value {
            Some(value) => {
                fresh.env(key, value);
            }
            None => {
                fresh.env_remove(key);
            }
        }
    }
    if let Some(dir) = command.get_current_dir() {
        fresh.current_dir(dir);
    }
    fresh
}

pub(crate) fn fresh_git_program() -> std::ffi::OsString {
    #[cfg(unix)]
    {
        let path = std::env::var_os("PATH").unwrap_or_default();
        resolve_git_program(&path)
    }
    #[cfg(not(unix))]
    {
        std::ffi::OsString::from("git")
    }
}

/// The first executable `git` on `path`, as an exec-style lookup would find
/// it; bare `git` when the search reaches a relative entry or finds nothing.
#[cfg(unix)]
fn resolve_git_program(path: &std::ffi::OsStr) -> std::ffi::OsString {
    use std::os::unix::fs::PermissionsExt as _;
    for dir in std::env::split_paths(path) {
        if !dir.is_absolute() {
            break;
        }
        let candidate = dir.join("git");
        if std::fs::metadata(&candidate)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        {
            return candidate.into_os_string();
        }
    }
    std::ffi::OsString::from("git")
}

/// A `git -C <dir>` command with the parent's repo-targeting env scrubbed.
/// When thegn (or its test suite, via a pre-commit hook) runs inside a git
/// hook, git exports GIT_DIR/GIT_INDEX_FILE/GIT_WORK_TREE — often as paths
/// RELATIVE to the outer repo — which would mis-target these explicit `-C`
/// invocations (`git worktree add` dies with "index file open failed").
#[track_caller]
pub fn git_cmd(dir: &Path) -> Command {
    git_cmd_inner(dir, &[], std::panic::Location::caller())
}

/// Build a Git command with its argv already available to spawn telemetry.
/// Used by bounded launch paths that know the arguments before the command is
/// constructed, so the stats table can retain the subcommand label.
#[track_caller]
pub(crate) fn git_cmd_with_args(dir: &Path, args: &[&str]) -> Command {
    git_cmd_with_args_at(dir, args, std::panic::Location::caller())
}

/// Build a command with labels for its argv while preserving non-UTF-8 bytes
/// in the actual arguments.
#[track_caller]
pub(crate) fn git_cmd_with_os_args<S: AsRef<std::ffi::OsStr>>(
    dir: &Path,
    labels: &[&str],
    prefix: &[&str],
    args: &[S],
) -> Command {
    let mut command = git_cmd_inner(dir, labels, std::panic::Location::caller());
    command.args(prefix).args(args);
    command
}

#[track_caller]
fn git_cmd_with_args_at(
    dir: &Path,
    args: &[&str],
    caller: &'static std::panic::Location<'static>,
) -> Command {
    let mut command = git_cmd_inner(dir, args, caller);
    command.args(args);
    command
}

fn git_cmd_inner(
    dir: &Path,
    args: &[&str],
    caller: &'static std::panic::Location<'static>,
) -> Command {
    crate::remote_tripwire::note(crate::remote_tripwire::Forbidden::Git, caller);
    // This is the shared entry point for host-side commands that use the
    // standard `Command` API directly (`output`, `status`, or `spawn`). Count
    // here so those paths share the same budget as the bounded Git runners.
    GIT_SPAWNS.fetch_add(1, Ordering::Relaxed);
    #[cfg(test)]
    THREAD_GIT_SPAWNS.with(|count| count.set(count.get() + 1));
    crate::git_spawn_stats::record_at(args, caller);
    let mut c = Command::new(git_program());
    c.arg("-C").arg(dir);
    // THE-225: host-side Git never runs a repository-configured fsmonitor
    // program (a sandboxed worker can write the shared or per-worktree config).
    c.args(["-c", "core.fsmonitor=false"]);
    for var in GIT_ENV_VARS {
        c.env_remove(var);
    }
    // Read-side housekeeping must never touch `.git/index.lock`. thegn hydrates
    // the sidebar on a recurring schedule (the ~5s model ticker plus the
    // 500ms-debounced diff fs-watcher, which fires up to ~2 Hz during active
    // editing) via `git status`/`git diff`, and those reads otherwise take git's
    // *optional* lock to refresh the racy-git index stat cache — contending with
    // any concurrent git the user runs in the same worktree. `GIT_OPTIONAL_LOCKS=0`
    // suppresses only those optional sub-operations; operations that *require* the
    // lock (add/commit/merge/rebase/worktree add/stash) still take it, so the write
    // path is unchanged.
    c.env("GIT_OPTIONAL_LOCKS", "0");
    c
}

/// Defensive self-heal for a non-bare MAIN checkout. Two independent repairs,
/// both no-ops on a linked worktree (its `.git` is a FILE):
///  1. strip a stray `core.worktree` from the shared `.git/config` — a leaked
///     GIT_DIR/GIT_WORK_TREE (agent shell, worktree op inside a git hook) can
///     write it there, after which every read (thegn's diff panel included)
///     retargets another tree;
///  2. fast-forward a working tree that went stale after its branch ref moved
///     out from under it (the fold advances `refs/heads/main` via plumbing, so
///     the main checkout's index+tree keep the old tip while `HEAD` already
///     points at the new one — see [`resync_ff_checkout`]).
///
/// Returns whether either repair did something.
pub fn heal_main_checkout_worktree(root: &Path) -> bool {
    // Only a main checkout has `.git` as a directory; linked worktrees have a
    // `.git` FILE and their per-worktree config rightly sets core.worktree.
    // `symlink_metadata`: a `.git` link is never followed (THE-371).
    if !std::fs::symlink_metadata(root.join(".git")).is_ok_and(|m| m.file_type().is_dir()) {
        return false;
    }
    let stripped = strip_stray_core_worktree(root);
    let resynced = resync_stale_main_checkout(root);
    stripped || resynced
}

/// Repair (1): drop a stray `core.worktree` from `<root>/.git/config` through
/// the no-follow, lock-serialised transaction in [`crate::git_config_heal`].
/// `Err` means the repair is uncertain and the caller must not go on to
/// resync a repository whose identity it could not verify.
fn strip_stray_core_worktree(root: &Path) -> bool {
    use crate::git_config_heal::{StripOutcome, strip_stray_core_worktree as txn};
    match txn(root) {
        StripOutcome::Unchanged => false,
        StripOutcome::Stripped => {
            tracing::warn!(
                target: "thegn::startup",
                root = %root.display(),
                "stripped stray core.worktree from main checkout config (was retargeting git at another worktree)"
            );
            true
        }
        StripOutcome::Refused(why) => {
            // Surfaced, never fatal: the stale-tree resync is independent of
            // this repair and must still run.
            let why: String = why.chars().take(200).collect();
            tracing::warn!(
                target: "thegn::startup",
                root = %root.display(),
                %why,
                "refused to repair main checkout git config"
            );
            false
        }
    }
}

/// What [`resync_ff_checkout`] decided about a stale main checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResyncOutcome {
    /// The working tree was fast-forwarded to `new`.
    Healed,
    /// Left untouched, with the reason (already coherent, real uncommitted work,
    /// detached/other branch, not a fast-forward, …).
    Skipped(&'static str),
    /// The `read-tree` merge itself failed (it aborts rather than clobber).
    Failed,
}

/// Fast-forward a MAIN checkout's index+working tree from `old` to `new` when —
/// and only when — it's a safe no-op-for-the-user fast-forward:
///  * `HEAD` is on `branch` (not detached, not some other branch);
///  * `new` descends from `old` (a fast-forward, never a rewrite);
///  * the index AND working tree still match `old` — i.e. there's no genuine
///    uncommitted work. Compared against `old`, NOT `HEAD`: after the fold moved
///    the ref, `HEAD` already resolves to `new`, so a `HEAD` diff would falsely
///    report the whole fast-forward as pending.
///
/// The mutation is `git read-tree -m -u old new`, a two-way merge that updates
/// the `old→new` paths, preserves untouched local edits, and ABORTS (→ `Failed`)
/// rather than overwrite anything — so even a mis-detection can only skip, never
/// destroy work. All git goes through [`git_cmd`].
pub fn resync_ff_checkout(root: &Path, branch: &str, old: &str, new: &str) -> ResyncOutcome {
    if old == new {
        return ResyncOutcome::Skipped("unchanged");
    }
    match git_out(root, &["symbolic-ref", "--quiet", "--short", "HEAD"]) {
        Some(b) if b == branch => {}
        Some(_) => return ResyncOutcome::Skipped("checkout on a different branch"),
        None => return ResyncOutcome::Skipped("detached HEAD"),
    }
    if !git_ok(root, &["merge-base", "--is-ancestor", old, new]) {
        return ResyncOutcome::Skipped("not a fast-forward");
    }
    // `diff-index --quiet <tree-ish>` exits non-zero on any difference; require
    // both the working tree and the staged index to still match `old`.
    if !git_ok(root, &["diff-index", "--quiet", old, "--"])
        || !git_ok(root, &["diff-index", "--quiet", "--cached", old, "--"])
    {
        return ResyncOutcome::Skipped("checkout has uncommitted changes");
    }
    if git_ok_fenced(root, &["read-tree", "-m", "-u", old, new]) {
        ResyncOutcome::Healed
    } else {
        ResyncOutcome::Failed
    }
}

/// One record from `git worktree list --porcelain -z`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeEntry {
    pub path: String,
    pub branch: Option<String>,
    pub bare: bool,
    pub locked: bool,
    pub prunable: bool,
    pub detached: bool,
}

/// Parse `git worktree list --porcelain -z` into detailed records.
///
/// The NUL framing and field grammar are strict: incomplete, duplicate,
/// unknown, or out-of-record fields are malformed input. `locked` and
/// `prunable` are retained so callers can classify those records explicitly.
pub fn parse_worktree_entries(porcelain: &str) -> Option<Vec<WorktreeEntry>> {
    const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
    const MAX_RECORDS: usize = 10_000;
    const MAX_RECORD_BYTES: usize = 64 * 1024;
    const MAX_PATH_BYTES: usize = 32 * 1024;
    if porcelain.len() > MAX_OUTPUT_BYTES {
        return None;
    }
    if porcelain.is_empty() {
        return Some(Vec::new());
    }
    if !porcelain.ends_with("\0\0") {
        return None;
    }

    let mut out = Vec::new();
    let mut record: Option<WorktreeEntry> = None;
    let mut has_head = false;
    let mut record_bytes = 0usize;
    let mut seen_paths = std::collections::HashSet::new();
    for field in porcelain[..porcelain.len() - 1].split('\0') {
        if !field.is_empty() {
            record_bytes = record_bytes.checked_add(field.len() + 1)?;
            if record_bytes > MAX_RECORD_BYTES {
                return None;
            }
        }
        if field.is_empty() {
            let entry = record.take()?;
            if (has_head && entry.bare) || (!has_head && !entry.bare) {
                return None;
            }
            if out.len() >= MAX_RECORDS {
                return None;
            }
            out.push(entry);
            has_head = false;
            record_bytes = 0;
        } else if let Some(path) = field.strip_prefix("worktree ") {
            if record.is_some()
                || path.is_empty()
                || path.len() > MAX_PATH_BYTES
                || !seen_paths.insert(path.to_owned())
            {
                return None;
            }
            record = Some(WorktreeEntry {
                path: path.to_string(),
                branch: None,
                bare: false,
                locked: false,
                prunable: false,
                detached: false,
            });
        } else if let Some(head) = field.strip_prefix("HEAD ") {
            if record.is_none()
                || !matches!(head.len(), 40 | 64)
                || !head.bytes().all(|byte| byte.is_ascii_hexdigit())
                || has_head
            {
                return None;
            }
            has_head = true;
        } else if let Some(branch) = field.strip_prefix("branch ") {
            let entry = record.as_mut()?;
            if !has_head
                || entry.bare
                || entry.branch.is_some()
                || entry.detached
                || branch.is_empty()
            {
                return None;
            }
            let branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
            if branch.is_empty() {
                return None;
            }
            entry.branch = Some(branch.to_string());
        } else if field == "detached" {
            let entry = record.as_mut()?;
            if !has_head || entry.bare || entry.detached || entry.branch.is_some() {
                return None;
            }
            entry.detached = true;
        } else if field == "bare" {
            let entry = record.as_mut()?;
            if entry.bare || has_head {
                return None;
            }
            entry.bare = true;
        } else if field == "locked" || field.starts_with("locked ") {
            let entry = record.as_mut()?;
            if entry.locked || (!has_head && !entry.bare) {
                return None;
            }
            entry.locked = true;
        } else if field == "prunable" || field.starts_with("prunable ") {
            let entry = record.as_mut()?;
            if entry.prunable || (!has_head && !entry.bare) {
                return None;
            }
            entry.prunable = true;
        } else {
            return None;
        }
    }
    record.is_none().then_some(out)
}

/// Parse `git worktree list --porcelain -z` into `(path, branch)` pairs.
///
/// THE-376 slice b: non-`-z` porcelain cannot frame a newline in a path.
/// Each record opens with `worktree <path>` and carries a branch only when one
/// is checked out (a detached or bare entry has none). Kept pure so malformed
/// framing and exact path preservation are unit-tested.
pub fn parse_worktree_branches(porcelain: &str) -> Option<Vec<(String, Option<String>)>> {
    parse_worktree_entries(porcelain)
        .map(|entries| entries.into_iter().map(|e| (e.path, e.branch)).collect())
}

/// The exact Git argv for the NUL-framed worktree listing protocol.
pub const WORKTREE_LIST_Z: [&str; 4] = ["worktree", "list", "--porcelain", "-z"];

/// Read and strictly parse the repository's NUL-framed worktree listing.
///
/// This uses `git worktree list --porcelain -z`, which requires Git 2.36 or
/// later. Older Git versions fail closed for callers of this helper.
pub fn worktree_branches(root: &Path) -> Option<Vec<(String, Option<String>)>> {
    let porcelain = worktree_list_text(root)?;
    match parse_worktree_branches(&porcelain) {
        Some(branches) => Some(branches),
        None => {
            tracing::debug!(target: "thegn::git", "malformed git worktree list --porcelain -z output");
            None
        }
    }
}

/// Read and strictly parse detailed worktree records from Git.
pub fn worktree_entries(root: &Path) -> Option<Vec<WorktreeEntry>> {
    let porcelain = worktree_list_text(root)?;
    match parse_worktree_entries(&porcelain) {
        Some(entries) => Some(entries),
        None => {
            tracing::debug!(target: "thegn::git", "malformed git worktree list --porcelain -z output");
            None
        }
    }
}

/// Byte-exact worktree listing: no trim, no lossy decode. A non-UTF-8 path
/// fails closed (`None`) rather than becoming a U+FFFD path naming nothing.
fn worktree_list_text(root: &Path) -> Option<String> {
    match git_out_strict(root, &WORKTREE_LIST_Z) {
        Ok(text) => Some(text),
        Err(crate::git_run::GitTextError::InvalidUtf8) => {
            tracing::debug!(target: "thegn::git", "non-UTF-8 git worktree list output");
            None
        }
        Err(crate::git_run::GitTextError::Failed(_)) => None,
    }
}

/// The worktree paths with `branch` checked out.
///
/// Git allows at most one, but "at most one" is not "the main checkout": a
/// linked worktree can hold the branch while the main checkout sits elsewhere.
/// Returning a list keeps the caller honest about that (and about a `--force`d
/// duplicate checkout).
pub fn checkouts_of_branch(pairs: &[(String, Option<String>)], branch: &str) -> Vec<String> {
    pairs
        .iter()
        .filter(|(_, b)| b.as_deref() == Some(branch))
        .map(|(p, _)| p.clone())
        .collect()
}

/// One worktree's resync result, for reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutResync {
    pub path: PathBuf,
    pub outcome: ResyncOutcome,
    /// The tip the working tree still holds, and the one the ref moved to —
    /// both needed to state a recovery command that can actually work.
    pub old: String,
    pub new: String,
}

impl CheckoutResync {
    /// The command that syncs this checkout by hand, for the cases git itself
    /// refused.
    ///
    /// It must be the same two-way merge the fold attempts, with the explicit
    /// old/new tips. The obvious-looking alternatives are all wrong here:
    /// `reset --hard` discards the uncommitted work that caused the skip, and
    /// `reset --keep <branch>` is a no-op for the working tree because `HEAD`
    /// *already* resolves to the new tip — it only unstages, leaving the landed
    /// files still missing from disk.
    pub fn manual_fix(&self) -> String {
        #[cfg(not(windows))]
        let shell = RecoveryShell::Posix;
        #[cfg(windows)]
        let shell = {
            let name = basename(&shell()).to_ascii_lowercase();
            if name.starts_with("pwsh") || name.starts_with("powershell") {
                RecoveryShell::PowerShell
            } else {
                RecoveryShell::Cmd
            }
        };
        self.manual_fix_for(shell)
    }

    fn manual_fix_for(&self, shell: RecoveryShell) -> String {
        format!(
            "git -C {} read-tree -m -u {} {}",
            shell.quote(&self.path.to_string_lossy()),
            shell.quote(&self.old),
            shell.quote(&self.new)
        )
    }
}

#[derive(Clone, Copy)]
enum RecoveryShell {
    Posix,
    // Selected only on Windows; unit tests cover them on every platform.
    #[cfg_attr(not(windows), allow(dead_code))]
    PowerShell,
    #[cfg_attr(not(windows), allow(dead_code))]
    Cmd,
}

impl RecoveryShell {
    fn quote(self, value: &str) -> String {
        match self {
            Self::Posix => sh_quote(value),
            Self::PowerShell => format!("'{}'", value.replace('\'', "''")),
            Self::Cmd
                if value
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "\\/:._-[]".contains(c)) =>
            {
                value.to_string()
            }
            Self::Cmd => format!("\"{value}\""),
        }
    }
}

/// Fast-forward EVERY worktree of `root` that has `branch` checked out.
///
/// The fold advances the target ref by pure plumbing, which moves it out from
/// under any live checkout of that branch: `HEAD` resolves to the new tip while
/// the index and working tree still hold `old`, so `git status` reports the
/// whole fold as pending deletions. That reads as a catastrophic accidental
/// deletion — and reacting to it with `git commit` reverts the merge that just
/// landed.
///
/// This used to run against the main checkout only, so a target branch living in
/// a linked worktree was never healed at all. Each candidate goes through
/// [`resync_ff_checkout`], which is safe by construction (it aborts rather than
/// clobber); the outcomes are returned so the caller can *say* what happened,
/// which is the other half of the fix — silence was the actual defect.
pub fn resync_branch_checkouts(
    root: &Path,
    branch: &str,
    old: &str,
    new: &str,
) -> Vec<CheckoutResync> {
    let Some(pairs) = worktree_branches(root) else {
        return Vec::new();
    };
    checkouts_of_branch(&pairs, branch)
        .into_iter()
        .map(|p| {
            let path = PathBuf::from(p);
            let mut outcome = resync_ff_checkout(&path, branch, old, new);
            // `resync_ff_checkout` refuses preemptively on ANY uncommitted work,
            // which is stricter than the operation needs: `read-tree -m -u` is a
            // two-way merge that keeps local edits to untouched paths and aborts
            // rather than clobber. So for the dirty case, ask git directly —
            // the common shape (an unrelated edit elsewhere in the tree) then
            // heals instead of being reported as a manual chore. A genuine
            // overlap still refuses, and is reported.
            if outcome == ResyncOutcome::Skipped("checkout has uncommitted changes") {
                outcome = if git_ok_fenced(&path, &["read-tree", "-m", "-u", old, new]) {
                    ResyncOutcome::Healed
                } else {
                    // git refused: the local edits genuinely overlap the landed
                    // paths. Say that, rather than the generic "has uncommitted
                    // changes" — the user needs to know it's an overlap.
                    ResyncOutcome::Skipped("uncommitted changes overlap the landed files")
                };
            }
            CheckoutResync {
                path,
                outcome,
                old: old.to_string(),
                new: new.to_string(),
            }
        })
        .collect()
}

/// Repair (2): a startup/switch-time coherence pass. If the main checkout's
/// working tree drifted stale (its branch ref moved but the tree didn't — e.g. a
/// fold in another process advanced it), fast-forward it. The working tree is
/// "stale" when it's dirty against `HEAD` yet cleanly equals a recent ANCESTOR
/// of `HEAD`; that ancestor is the real `old` tip to fast-forward from. Bounded
/// to the last 50 commits, and short-circuited before the walk whenever the
/// dirtiness is ordinary unstaged work — so a checkout with real edits costs
/// three cheap probes and skips, never the full ancestor scan. Returns whether
/// it healed.
fn resync_stale_main_checkout(root: &Path) -> bool {
    let Some(branch) = git_out(root, &["symbolic-ref", "--quiet", "--short", "HEAD"]) else {
        return false; // detached — nothing to fast-forward onto
    };
    let Some(head) = git_out(root, &["rev-parse", "HEAD"]) else {
        return false;
    };
    // Fast path: already coherent (the overwhelmingly common case — two git
    // calls and out).
    if git_ok(root, &["diff-index", "--quiet", "HEAD", "--"]) {
        return false;
    }
    // Dirty vs HEAD — but a ref-advance drift leaves the working tree byte-equal
    // to the index (only the ref moved). If the working tree instead differs from
    // the index, that's genuine unstaged editing, not drift → skip before the
    // (potentially 50-probe) ancestor walk.
    if !git_ok(root, &["diff-files", "--quiet"]) {
        return false;
    }
    // Find the ancestor the tree cleanly matches (that's `old`).
    let Some(ancestors) = git_out(root, &["rev-list", "--max-count=50", "HEAD"]) else {
        return false;
    };
    for anc in ancestors.lines() {
        if anc == head {
            continue; // HEAD itself already ruled out as dirty above
        }
        if git_ok(root, &["diff-index", "--quiet", anc, "--"])
            && git_ok(root, &["diff-index", "--quiet", "--cached", anc, "--"])
        {
            let healed = matches!(
                resync_ff_checkout(root, &branch, anc, &head),
                ResyncOutcome::Healed
            );
            if healed {
                tracing::warn!(
                    target: "thegn::startup",
                    root = %root.display(),
                    branch = %branch,
                    "fast-forwarded stale main checkout working tree to its branch tip"
                );
            }
            return healed;
        }
    }
    false
}

/// Resolve the shared git-common dir (the canonical `.git`) for a worktree,
/// WITHOUT shelling out. A main checkout's `.git` is a directory; a linked
/// worktree's `.git` is a file `gitdir: <per-worktree-gitdir>`, whose
/// `commondir` file points at the shared `.git`. Used to key the per-repo git
/// lock so every worktree of a repo serializes on the same lock file.
pub fn git_common_dir(worktree: &Path) -> PathBuf {
    let dot_git = worktree.join(".git");
    if dot_git.is_dir() {
        return dot_git;
    }
    if let Ok(text) = std::fs::read_to_string(&dot_git)
        && let Some(p) = text
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("gitdir:"))
            .map(str::trim)
    {
        let gitdir = if Path::new(p).is_absolute() {
            PathBuf::from(p)
        } else {
            worktree.join(p)
        };
        if let Ok(cd) = std::fs::read_to_string(gitdir.join("commondir")) {
            let cd = cd.trim();
            return if Path::new(cd).is_absolute() {
                PathBuf::from(cd)
            } else {
                gitdir.join(cd)
            };
        }
        // A submodule's gitdir lives directly under `<superproject>/.git/modules`
        // and is itself the common directory. Its linked worktrees point back
        // here with `commondir`, but the checkout has no `commondir` file.
        if gitdir.join("objects").is_dir() {
            return gitdir;
        }
        // Fallback for linked worktrees without a `commondir` file:
        // `<gitdir>/../..` is `<canonical>/.git`.
        if let Some(parent2) = gitdir.parent().and_then(Path::parent) {
            return parent2.to_path_buf();
        }
    }
    dot_git
}

fn git_lock_key(worktree: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(git_common_dir(worktree))
}

fn git_lock_key_from_common_dir(common_dir: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(common_dir)
}

static GIT_WRITE_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A process-wide counter that advances every time thegn finishes a git
/// MUTATION it ran itself (see [`GitWriteScope`], [`GitLock`]). Snapshot-style
/// caches of git reads (THE-718) key on it next to the fs-watcher's change
/// generation, so a refresh requested right after an in-app write can never be
/// served a pre-write snapshot while the asynchronous fs event is in flight.
pub fn git_write_epoch() -> u64 {
    GIT_WRITE_EPOCH.load(std::sync::atomic::Ordering::SeqCst)
}

/// Advance [`git_write_epoch`] by one.
pub fn note_git_write() {
    tracing::debug!(target: "thegn::watch", "git write epoch advanced");
    GIT_WRITE_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// RAII marker around a git mutation: advances [`git_write_epoch`] when it
/// drops (success or failure, a half-applied write still changed state).
#[must_use = "the epoch advances when the scope drops, so hold it across the write"]
pub struct GitWriteScope(());

impl GitWriteScope {
    pub fn begin() -> Self {
        Self(())
    }
}

impl Drop for GitWriteScope {
    fn drop(&mut self) {
        note_git_write();
    }
}

/// A held cross-process advisory lock around git MUTATIONS on a shared repo.
/// The lock coordinates thegn processes that acquire it; ordinary Git commands
/// do not honor it. `flock` is advisory and tied to the open fd, so it
/// auto-releases on `Drop` and process death. Reads stay lock-free.
#[must_use = "the lock releases as soon as the guard is dropped"]
pub struct GitLock {
    // Held purely for RAII: the unix Drop unlocks explicitly; on Windows the
    // exclusive share mode releases when the handle closes (field unread).
    #[cfg_attr(windows, allow(dead_code))]
    file: Option<std::fs::File>,
    // Retains the local FIFO position until the OS lock has been released.
    #[allow(dead_code)]
    queue: Option<GitLockQueueTicket>,
    // The acquired lock path and the identity captured from its held handle.
    held_file: Option<GitLockFile>,
}

struct GitLockFile {
    path: PathBuf,
    identity: String,
}

impl GitLock {
    fn reentrant() -> Self {
        Self {
            file: None,
            queue: None,
            held_file: None,
        }
    }

    fn acquired(
        file: std::fs::File,
        queue: Option<GitLockQueueTicket>,
        path: PathBuf,
    ) -> std::io::Result<Self> {
        let identity = lock_file_identity_from_handle(&file)?;
        Ok(Self {
            file: Some(file),
            queue,
            held_file: Some(GitLockFile { path, identity }),
        })
    }

    /// Verify the lock path still names the regular file held by this guard,
    /// without following symlinks. Fails if the path is missing, replaced,
    /// substituted with a symlink, or its identity cannot be established.
    pub fn verify_current(&self) -> std::io::Result<()> {
        let held = self.held_file.as_ref().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "git-mutation lock does not retain a lock file",
            )
        })?;
        let current = current_lock_file_identity(&held.path)?;
        if current != held.identity {
            return Err(std::io::Error::other(format!(
                "git-mutation lock {} was replaced",
                held.path.display()
            )));
        }
        Ok(())
    }
}

#[cfg(unix)]
fn lock_file_identity_from_handle(file: &std::fs::File) -> std::io::Result<String> {
    use std::os::unix::fs::MetadataExt as _;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "git-mutation lock is not a regular file",
        ));
    }
    Ok(format!("{:x}:{:x}", metadata.dev(), metadata.ino()))
}

#[cfg(unix)]
fn current_lock_file_identity(path: &Path) -> std::io::Result<String> {
    use std::os::unix::fs::MetadataExt as _;
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    Ok(format!("{:x}:{:x}", metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
fn lock_file_identity_from_handle(file: &std::fs::File) -> std::io::Result<String> {
    windows_handle_file_identity(file)
}

#[cfg(windows)]
fn current_lock_file_identity(path: &Path) -> std::io::Result<String> {
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    windows_handle_file_identity(&file)
}

#[cfg(not(any(unix, windows)))]
fn lock_file_identity_from_handle(_file: &std::fs::File) -> std::io::Result<String> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "git-mutation lock identity is unavailable on this platform",
    ))
}

#[cfg(not(any(unix, windows)))]
fn current_lock_file_identity(_path: &Path) -> std::io::Result<String> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "git-mutation lock identity is unavailable on this platform",
    ))
}

struct GitLockQueue {
    next: u64,
    waiting: Vec<u64>,
}

struct GitLockQueueEntry {
    state: Mutex<GitLockQueue>,
    changed: Condvar,
}

struct GitLockQueueTicket {
    queue: Arc<GitLockQueueEntry>,
    id: u64,
}

static GIT_LOCK_QUEUES: OnceLock<Mutex<HashMap<PathBuf, Arc<GitLockQueueEntry>>>> = OnceLock::new();

fn git_lock_queue(key: &Path) -> Arc<GitLockQueueEntry> {
    let queues = GIT_LOCK_QUEUES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut queues = queues
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Arc::clone(queues.entry(key.to_path_buf()).or_insert_with(|| {
        Arc::new(GitLockQueueEntry {
            state: Mutex::new(GitLockQueue {
                next: 0,
                waiting: Vec::new(),
            }),
            changed: Condvar::new(),
        })
    }))
}

/// Longest a cancellable git-mutation wait sleeps before rechecking its flag.
const GIT_LOCK_CANCEL_POLL: Duration = Duration::from_millis(50);

fn git_lock_wait_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire))
}

fn git_lock_wait_cancelled_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::Interrupted,
        "git-mutation lock wait was cancelled",
    )
}

impl GitLockQueueTicket {
    fn acquire(
        key: &Path,
        wait: Duration,
        cancel: Option<&AtomicBool>,
    ) -> std::io::Result<(Self, Duration)> {
        let queue = git_lock_queue(key);
        let mut state = queue
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = state.next;
        state.next = state.next.wrapping_add(1);
        let position = state.waiting.len().saturating_add(1) as u32;
        state.waiting.push(id);
        let budget = wait.saturating_mul(position);
        let deadline = Instant::now().checked_add(budget).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "git-mutation queue wait is too large",
            )
        })?;
        loop {
            if state.waiting.first() == Some(&id) {
                return Ok((
                    Self {
                        queue: Arc::clone(&queue),
                        id,
                    },
                    budget,
                ));
            }
            if git_lock_wait_cancelled(cancel) {
                state.waiting.retain(|queued| *queued != id);
                queue.changed.notify_all();
                return Err(git_lock_wait_cancelled_error());
            }
            let now = Instant::now();
            if now >= deadline {
                state.waiting.retain(|queued| *queued != id);
                queue.changed.notify_all();
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("timed out waiting in git-mutation queue at position {position}"),
                ));
            }
            let mut slice = deadline.saturating_duration_since(now);
            if cancel.is_some() {
                slice = slice.min(GIT_LOCK_CANCEL_POLL);
            }
            let (next, _) = queue
                .changed
                .wait_timeout(state, slice)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state = next;
        }
    }
}

impl Drop for GitLockQueueTicket {
    fn drop(&mut self) {
        let mut state = self
            .queue
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.waiting.retain(|queued| *queued != self.id);
        self.queue.changed.notify_all();
    }
}

thread_local! {
    static GIT_MUTATION_TXNS: std::cell::RefCell<Vec<(PathBuf, usize, std::rc::Rc<GitLock>)>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn mutation_txn_is_active(key: &Path) -> bool {
    GIT_MUTATION_TXNS.with_borrow(|txns| txns.iter().any(|(held, _, _)| held == key))
}

/// Acquire the per-repo git-mutation lock at `<git-common>/thegn-git.lock`.
/// This typed API reports failure so a required mutation can refuse to run.
/// It blocks while another holder has the lock; call only on background
/// threads. The lock coordinates thegn callers only, not ordinary Git.
// The `fcntl::Flock` replacement takes ownership of the file (RAII guard),
// which doesn't fit this guard's separate Drop unlock; the raw call is still
// sound here — migrate both together.
#[allow(deprecated)]
#[cfg(not(windows))]
pub fn try_lock_git_mutations(worktree: &Path) -> std::io::Result<GitLock> {
    let key = git_lock_key(worktree)?;
    if mutation_txn_is_active(&key) {
        return Ok(GitLock::reentrant());
    }
    let (path, file) = open_git_mutation_lock_file(&key)?;
    file.lock()?;
    GitLock::acquired(file, None, path)
}

#[cfg(not(windows))]
fn open_git_mutation_lock_file(key: &Path) -> std::io::Result<(PathBuf, std::fs::File)> {
    let path = key.join("thegn-git.lock");
    let file = match crate::fsperm::open_regular_file_nofollow(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match crate::fsperm::create_owner_only_exclusive(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    crate::fsperm::open_regular_file_nofollow(&path)?
                }
                Err(error) => return Err(error),
            }
        }
        Err(error) => return Err(error),
    };
    Ok((path, file))
}

#[cfg(windows)]
/// Acquire the per-repo git-mutation lock using an exclusive Windows handle.
/// This reports failures so required mutations can refuse to run.
pub fn try_lock_git_mutations(worktree: &Path) -> std::io::Result<GitLock> {
    let key = git_lock_key(worktree)?;
    if mutation_txn_is_active(&key) {
        return Ok(GitLock::reentrant());
    }
    let path = key.join("thegn-git.lock");
    // On Windows, opening a file with `share_read=false` and `share_write=false`
    // creates an exclusive lock at the filesystem level.
    // However, Rust's stdlib doesn't expose sharing modes directly in OpenOptions without `std::os::windows::fs::OpenOptionsExt`.
    use std::os::windows::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        // Never truncate: this is a lock file whose existence is the signal,
        // and a truncating open would race a concurrent holder. Matches the
        // unix arm above (which spells the same intent out).
        .truncate(false)
        .share_mode(0) // 0 = exclusive lock
        .open(&path)?;
    GitLock::acquired(file, None, path)
}

/// Acquire the git-mutation lock, waiting at most `wait` for another thegn
/// holder. Required write paths should use this bounded API so contention can
/// never block a worker indefinitely.
pub fn try_lock_git_mutations_within(worktree: &Path, wait: Duration) -> std::io::Result<GitLock> {
    lock_git_mutations_within(worktree, wait, None)
}

/// Like [`try_lock_git_mutations_within`], but also gives up with
/// [`std::io::ErrorKind::Interrupted`] shortly after `cancel` is set, so an
/// abandoned waiter (for example a disconnected client's request) stops
/// queueing instead of running out its whole budget.
pub fn try_lock_git_mutations_within_cancellable(
    worktree: &Path,
    wait: Duration,
    cancel: &AtomicBool,
) -> std::io::Result<GitLock> {
    lock_git_mutations_within(worktree, wait, Some(cancel))
}

#[allow(deprecated)]
#[cfg(not(windows))]
fn lock_git_mutations_within(
    worktree: &Path,
    wait: Duration,
    cancel: Option<&AtomicBool>,
) -> std::io::Result<GitLock> {
    lock_git_mutations_key_within(git_lock_key(worktree)?, wait, cancel)
}

/// Acquire the bounded git-mutation lock using a previously captured Git
/// common directory. The path is canonicalized so it selects the same queue
/// and lock file as callers that resolve the common directory from a worktree.
#[allow(deprecated)]
pub fn try_lock_git_mutations_in_common_dir_within(
    common_dir: &Path,
    wait: Duration,
) -> std::io::Result<GitLock> {
    lock_git_mutations_key_within(git_lock_key_from_common_dir(common_dir)?, wait, None)
}

/// Cancellable form of [`try_lock_git_mutations_in_common_dir_within`].
pub fn try_lock_git_mutations_in_common_dir_within_cancellable(
    common_dir: &Path,
    wait: Duration,
    cancel: &AtomicBool,
) -> std::io::Result<GitLock> {
    lock_git_mutations_key_within(
        git_lock_key_from_common_dir(common_dir)?,
        wait,
        Some(cancel),
    )
}

#[allow(deprecated)]
#[cfg(not(windows))]
fn lock_git_mutations_key_within(
    key: PathBuf,
    wait: Duration,
    cancel: Option<&AtomicBool>,
) -> std::io::Result<GitLock> {
    if mutation_txn_is_active(&key) {
        return Ok(GitLock::reentrant());
    }
    let (queue, budget) = GitLockQueueTicket::acquire(&key, wait, cancel)?;
    let (path, file) = open_git_mutation_lock_file(&key)?;
    let deadline = Instant::now().checked_add(budget).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("git-mutation lock wait is too large for {}", path.display()),
        )
    })?;
    let mut backoff = Duration::from_millis(5);
    loop {
        if git_lock_wait_cancelled(cancel) {
            return Err(git_lock_wait_cancelled_error());
        }
        match file.try_lock() {
            Ok(()) => {
                return GitLock::acquired(file, Some(queue), path);
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
            Err(std::fs::TryLockError::WouldBlock) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!(
                            "timed out waiting {:?} for git-mutation lock {}",
                            budget,
                            path.display()
                        ),
                    ));
                }
                std::thread::sleep(backoff.min(deadline.saturating_duration_since(now)));
                backoff = (backoff * 2).min(Duration::from_millis(50));
            }
        }
    }
}

#[cfg(windows)]
fn lock_git_mutations_within(
    worktree: &Path,
    wait: Duration,
    cancel: Option<&AtomicBool>,
) -> std::io::Result<GitLock> {
    lock_git_mutations_key_within(git_lock_key(worktree)?, wait, cancel)
}

#[cfg(windows)]
fn lock_git_mutations_key_within(
    key: PathBuf,
    wait: Duration,
    cancel: Option<&AtomicBool>,
) -> std::io::Result<GitLock> {
    use std::os::windows::fs::OpenOptionsExt;

    if mutation_txn_is_active(&key) {
        return Ok(GitLock::reentrant());
    }
    let (queue, budget) = GitLockQueueTicket::acquire(&key, wait, cancel)?;
    let path = key.join("thegn-git.lock");
    let deadline = Instant::now().checked_add(budget).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("git-mutation lock wait is too large for {}", path.display()),
        )
    })?;
    let mut backoff = Duration::from_millis(5);
    loop {
        if git_lock_wait_cancelled(cancel) {
            return Err(git_lock_wait_cancelled_error());
        }
        let result = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .share_mode(0)
            .open(&path);
        match result {
            Ok(file) => {
                return GitLock::acquired(file, Some(queue), path);
            }
            Err(error) if error.raw_os_error() == Some(32) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!(
                            "timed out waiting {:?} for git-mutation lock {}",
                            budget,
                            path.display()
                        ),
                    ));
                }
                std::thread::sleep(backoff.min(deadline.saturating_duration_since(now)));
                backoff = (backoff * 2).min(Duration::from_millis(50));
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(not(windows))]
impl Drop for GitLock {
    #[allow(deprecated)] // explicit unlock preserves the existing raw-lock release behavior
    fn drop(&mut self) {
        note_git_write();
        if let Some(file) = &self.file
            && let Err(error) = file.unlock()
        {
            tracing::debug!(target: "thegn::git", %error, "failed to explicitly unlock git-mutation file");
        }
    }
}

#[cfg(windows)]
impl Drop for GitLock {
    fn drop(&mut self) {
        note_git_write();
        // Just closing the file releases the share mode lock on Windows.
    }
}

/// THE-372 slice a: the cross-process git-mutation lock held for one logical
/// operation; reentrant for this thread only.
#[must_use = "the transaction releases its lock when dropped"]
pub struct MutationTxn {
    key: PathBuf,
    lock: Option<std::rc::Rc<GitLock>>,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl MutationTxn {
    pub fn key(&self) -> &Path {
        &self.key
    }
}

/// Begin a transaction that holds the repository mutation lock. Nested calls
/// on this thread and canonical repository key share the outer lock.
pub fn begin_git_mutation(worktree: &Path, wait: Duration) -> std::io::Result<MutationTxn> {
    let key = git_lock_key(worktree)?;
    let nested_lock = GIT_MUTATION_TXNS.with_borrow_mut(|txns| {
        if let Some((_, depth, lock)) = txns.iter_mut().find(|(held, _, _)| held == &key) {
            *depth += 1;
            Some(std::rc::Rc::clone(lock))
        } else {
            None
        }
    });
    let lock = match nested_lock {
        Some(lock) => lock,
        None => {
            let lock = std::rc::Rc::new(try_lock_git_mutations_within(worktree, wait)?);
            GIT_MUTATION_TXNS
                .with_borrow_mut(|txns| txns.push((key.clone(), 1, std::rc::Rc::clone(&lock))));
            lock
        }
    };
    Ok(MutationTxn {
        key,
        lock: Some(lock),
        _not_send: std::marker::PhantomData,
    })
}

impl Drop for MutationTxn {
    fn drop(&mut self) {
        let release_outer = GIT_MUTATION_TXNS.with_borrow_mut(|txns| {
            match txns.iter().position(|(held, _, _)| held == &self.key) {
                Some(index) if txns[index].1 > 1 => {
                    txns[index].1 -= 1;
                    Some(false)
                }
                Some(index) => {
                    txns.remove(index);
                    Some(true)
                }
                None => None,
            }
        });
        let Some(release_outer) = release_outer else {
            debug_assert!(
                false,
                "mutation transaction missing from its thread registry"
            );
            return;
        };
        if release_outer {
            drop(self.lock.take());
        }
    }
}

/// Run `git -C <dir> <args...>`, returning trimmed stdout on success (None on
/// failure or empty output).
///
/// **Empty output collapses to `None`, so this cannot distinguish "git said
/// nothing" from "git failed".** For a command whose empty output is a
/// meaningful answer — `status --porcelain` on a clean tree, `diff --name-only`
/// with no changes — use [`git_out_allow_empty`] instead. Reading "clean" as
/// "failed" inverts a guard, and doing exactly that made a background reclaim
/// skip every worktree it was supposed to process (THE-677).
pub fn git_out(dir: &Path, args: &[&str]) -> Option<String> {
    git_out_allow_empty(dir, args).filter(|s| !s.is_empty())
}

static GIT_SPAWNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(test)]
thread_local! {
    static THREAD_GIT_SPAWNS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Number of Git launches requested on the current thread. Test-only, so a
/// regression can count its own probes without interference from parallel
/// tests sharing the process-global counter.
#[cfg(test)]
pub(crate) fn thread_git_spawn_count() -> u64 {
    THREAD_GIT_SPAWNS.with(|count| count.get())
}

/// Number of Git launches requested through core's shared command entry point.
///
/// `git_cmd` returns `std::process::Command`, so this includes commands built
/// through that entry point before the standard library is asked to launch
/// them. Direct bounded runners are counted at their own launch seam.
pub fn core_git_spawn_count() -> u64 {
    GIT_SPAWNS.load(Ordering::Relaxed)
}

/// Record a git subprocess spawned outside the core's direct Git helpers.
pub fn note_core_git_spawn() {
    GIT_SPAWNS.fetch_add(1, Ordering::Relaxed);
}

/// Count and attribute a Git spawn at a direct host callsite that doesn't use
/// the bounded Git runner. The command label is intentionally unknown when the
/// caller only has a prepared `Command`.
#[track_caller]
pub fn note_core_git_spawn_at_site() {
    crate::remote_tripwire::note(
        crate::remote_tripwire::Forbidden::Git,
        std::panic::Location::caller(),
    );
    GIT_SPAWNS.fetch_add(1, Ordering::Relaxed);
    crate::git_spawn_stats::record_at(&[], std::panic::Location::caller());
}

/// Run `git -C <dir> <args...>`, returning trimmed stdout on success — including
/// **empty** stdout as `Some("")`. `None` means the command could not be run or
/// exited non-zero, which is a different fact from an empty answer.
pub fn git_out_allow_empty(dir: &Path, args: &[&str]) -> Option<String> {
    git_out_allow_empty_with_policy(dir, args, &bounded_git_read_policy())
}

/// Run `git -C <dir> <args...>` and return stdout bytes untouched (no trim, no
/// decode). Empty stdout is `Ok(vec![])`; any other outcome is `Err`.
pub fn git_out_raw(dir: &Path, args: &[&str]) -> Result<Vec<u8>, crate::git_run::GitOutcome> {
    let cancel = AtomicBool::new(false);
    match crate::git_run::git_run(dir, args, &bounded_git_read_policy(), &cancel) {
        crate::git_run::GitOutcome::Ok(bytes) => Ok(bytes),
        crate::git_run::GitOutcome::EmptyOk => Ok(Vec::new()),
        other => {
            tracing::debug!(
                target: "thegn::git",
                command = args.first().copied().unwrap_or("<missing>"),
                outcome = git_outcome_class(&other),
                "bounded git command failed"
            );
            Err(other)
        }
    }
}

/// `git -C <dir> <args...>` on the bounded read policy: trimmed stdout
/// (lossy UTF-8, like [`git_out_allow_empty`]) on success, empty included;
/// the typed [`GitOutcome`](crate::git_run::GitOutcome) on every failure, so a
/// caller can tell "git said no" (`Exit`) from "git could not answer"
/// (`Timeout`, `Spawn`, ...).
pub fn git_out_result(dir: &Path, args: &[&str]) -> Result<String, crate::git_run::GitOutcome> {
    let bytes = git_out_raw(dir, args)?;
    Ok(String::from_utf8_lossy(&bytes).trim().to_string())
}

/// Why [`git_out_path`] could not produce a path.
#[derive(Debug)]
pub enum GitPathError {
    /// The Git command failed, timed out, or could not be run.
    Git(crate::git_run::GitOutcome),
    /// Git succeeded but printed no path.
    Empty,
    /// The output was not exactly one path (embedded newline or NUL, or not
    /// representable as a native path).
    Malformed,
    /// A remote or provider location printed a path that is not valid UTF-8,
    /// so it cannot be passed back over the transport as a command argument.
    UnsupportedRemotePath,
}

impl std::fmt::Display for GitPathError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Git(outcome) => write!(f, "{outcome}"),
            Self::Empty => f.write_str("git printed no path"),
            Self::Malformed => f.write_str("git printed a malformed path"),
            Self::UnsupportedRemotePath => f.write_str(
                "the remote path is not valid UTF-8 and cannot be passed back over the transport",
            ),
        }
    }
}

impl std::error::Error for GitPathError {}

/// Strip exactly one trailing line terminator (`\n`, optionally preceded by a
/// `\r` for Git for Windows) and validate that what remains is one path.
/// Nothing else is trimmed: a path may legitimately end in whitespace.
pub(crate) fn path_bytes_from_output(bytes: &[u8]) -> Result<&[u8], GitPathError> {
    let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let body = if body.len() != bytes.len() {
        body.strip_suffix(b"\r").unwrap_or(body)
    } else {
        body
    };
    if body.is_empty() {
        return Err(GitPathError::Empty);
    }
    if body.iter().any(|b| *b == b'\n' || *b == 0) {
        return Err(GitPathError::Malformed);
    }
    Ok(body)
}

/// Run `git -C <dir> <args...>` for a command that prints exactly one path
/// (`rev-parse --show-toplevel`, `--git-common-dir`, ...) and return it
/// losslessly: no trimming beyond the single line terminator, no lossy UTF-8
/// decode.
pub fn git_out_path(dir: &Path, args: &[&str]) -> Result<PathBuf, GitPathError> {
    let bytes = git_out_raw(dir, args).map_err(GitPathError::Git)?;
    let body = path_bytes_from_output(&bytes)?;
    path_from_git_bytes(body).ok_or(GitPathError::Malformed)
}

/// Run `git -C <dir> <args...>` and decode stdout strictly as UTF-8.
///
/// For NUL-framed or byte-exact output; callers that want a trimmed single
/// value trim it themselves.
pub fn git_out_strict(dir: &Path, args: &[&str]) -> Result<String, crate::git_run::GitTextError> {
    let cancel = AtomicBool::new(false);
    let outcome = crate::git_run::git_run(dir, args, &bounded_git_read_policy(), &cancel);
    if !outcome.is_success() {
        tracing::debug!(
            target: "thegn::git",
            command = args.first().copied().unwrap_or("<missing>"),
            outcome = git_outcome_class(&outcome),
            "bounded git command failed"
        );
    }
    outcome.into_text()
}

fn bounded_git_read_policy() -> crate::git_run::GitPolicy {
    crate::git_run::GitPolicy {
        stdout_cap: crate::git_run::READ_STDOUT_CAP,
        ..crate::git_run::GitPolicy::read(crate::remote::GITLOC_READ_DEADLINE)
    }
}

fn git_out_allow_empty_with_policy(
    dir: &Path,
    args: &[&str],
    policy: &crate::git_run::GitPolicy,
) -> Option<String> {
    let cancel = AtomicBool::new(false);
    let outcome = crate::git_run::git_run(dir, args, policy, &cancel);
    match outcome {
        crate::git_run::GitOutcome::Ok(bytes) => {
            Some(String::from_utf8_lossy(&bytes).trim().to_string())
        }
        crate::git_run::GitOutcome::EmptyOk => Some(String::new()),
        other => {
            tracing::debug!(
                target: "thegn::git",
                command = args.first().copied().unwrap_or("<missing>"),
                outcome = git_outcome_class(&other),
                "bounded git command failed"
            );
            None
        }
    }
}

pub(crate) fn git_outcome_class(outcome: &crate::git_run::GitOutcome) -> &'static str {
    match outcome {
        crate::git_run::GitOutcome::Ok(_) => "ok",
        crate::git_run::GitOutcome::EmptyOk => "empty_ok",
        crate::git_run::GitOutcome::EmptyRefused => "empty_refused",
        crate::git_run::GitOutcome::Exit { .. } => "exit",
        crate::git_run::GitOutcome::Spawn(_) => "spawn",
        crate::git_run::GitOutcome::Supervise(_) => "supervise",
        crate::git_run::GitOutcome::Timeout => "timeout",
        crate::git_run::GitOutcome::Cancelled => "cancelled",
        crate::git_run::GitOutcome::OutputLimit(_) => "output_limit",
    }
}

/// The last path component of a string (no trailing-slash handling needed
/// here). Splits on both separators so Windows paths (`C:\…\worktree`) and
/// unix paths resolve the same — display strings flow through here on every
/// platform (tab titles, sidebar rows, pin cwds).
pub fn basename(s: &str) -> &str {
    s.rsplit(['/', '\\']).next().unwrap_or(s)
}

#[cfg(not(windows))]
pub fn shell() -> String {
    shell_from(std::env::var("SHELL").ok())
}

/// `$SHELL` when set and non-blank, else `/bin/sh`. An exported-but-empty
/// `SHELL` would otherwise become `Command::new("")`, which can never spawn.
#[cfg(not(windows))]
fn shell_from(var: Option<String>) -> String {
    var.filter(|sh| !sh.trim().is_empty())
        .unwrap_or_else(|| "/bin/sh".into())
}

#[cfg(windows)]
pub fn shell() -> String {
    which_path("pwsh.exe")
        .or_else(|| which_path("powershell.exe"))
        .unwrap_or_else(|| std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".into()))
}

// `spawn_detached` lived here and leaked: it did `let _ = Command::…spawn()`, and
// `std::process::Child` does not wait on drop, so every detached launch left a
// zombie. It had **no callers** — everything real goes through
// `thegn_host::actions::spawn_detached_reaped`, which owns the child — and being
// `pub` is why dead-code analysis never flagged it. Removed rather than fixed: a
// second detached-spawn helper with the more inviting name is how the leak comes
// back. Found by `spawn_ratchet_tests` (THE-702).

/// Set the terminal (pane) window title via OSC. Any program run afterwards
/// (vim, lazygit, …) overrides it as usual, so this just seeds a sensible
/// default (the branch/worktree name).
pub fn set_terminal_title(title: &str) {
    use std::io::Write;
    crate::out!("\u{1b}]0;{title}\u{07}");
    let _ = std::io::stdout().flush(); // best-effort: title flush at exit: display-only
}

/// Replace this process with an interactive login shell.
#[cfg(not(windows))]
pub fn exec_shell() -> ! {
    let sh = shell();
    let err = Command::new(&sh).arg("-l").exec();
    msg::die(&format!("exec {sh} failed: {err}"));
}

#[cfg(windows)]
pub fn exec_shell() -> ! {
    let sh = shell();
    let mut cmd = Command::new(&sh);
    let err = if sh.ends_with("pwsh.exe") || sh.ends_with("powershell.exe") {
        cmd.arg("-NoLogo").spawn().and_then(|mut c| c.wait())
    } else {
        cmd.spawn().and_then(|mut c| c.wait())
    };
    msg::die(&format!("exec {sh} failed: {:?}", err));
}

#[cfg(not(windows))]
pub fn exec_shell_cmd(cmd: &str) -> ! {
    let sh = shell();
    let err = Command::new(&sh).arg("-lc").arg(cmd).exec();
    msg::die(&format!("exec {sh} failed: {err}"));
}

#[cfg(windows)]
pub fn exec_shell_cmd(cmd: &str) -> ! {
    let sh = shell();
    let mut c = Command::new(&sh);
    let err = if sh.ends_with("pwsh.exe") || sh.ends_with("powershell.exe") {
        c.args(["-NoProfile", "-Command", cmd])
            .spawn()
            .and_then(|mut proc| proc.wait())
    } else if sh.ends_with("cmd.exe") {
        c.args(["/C", cmd]).spawn().and_then(|mut proc| proc.wait())
    } else {
        c.arg("-c")
            .arg(cmd)
            .spawn()
            .and_then(|mut proc| proc.wait())
    };
    msg::die(&format!("exec {sh} failed: {:?}", err));
}

#[cfg(not(windows))]
pub fn exec_command(prog: &str, args: &[&str]) -> ! {
    let err = Command::new(prog).args(args).exec();
    msg::die(&format!("exec {prog} failed: {err}"));
}

#[cfg(windows)]
pub fn exec_command(prog: &str, args: &[&str]) -> ! {
    let err = Command::new(prog)
        .args(args)
        .spawn()
        .and_then(|mut proc| proc.wait());
    msg::die(&format!("exec {prog} failed: {:?}", err));
}

/// Single-quote a string for POSIX `sh -c` / ssh remote commands so paths with
/// spaces or specials survive. Bare words (alnum + a few safe punctuation) pass
/// through unquoted for readability — except a word starting with `=`, which
/// zsh (a common remote login shell) expands as `=cmd` to a command path.
pub fn sh_quote(s: &str) -> String {
    if sh_quote_is_bare(s) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Whether `sh_quote` can pass this value through without adding quotes.
pub(crate) fn sh_quote_is_bare(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('=')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:@%+,".contains(c))
}

/// Join an argv into a single shell-quoted command string (for `sh -lc` bodies
/// and ssh/mosh remote commands).
pub fn sh_join(argv: &[String]) -> String {
    argv.iter()
        .map(|a| sh_quote(a))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Run `git -C <dir> <args...>`, returning success (stdout/stderr discarded).
pub fn git_ok(dir: &Path, args: &[&str]) -> bool {
    git_ok_with_policy(dir, args, &bounded_git_read_policy())
}

/// [`git_ok`] for host-automatic mutations: repository hooks are fenced off
/// (THE-225). `read-tree -m -u` runs the repository's `post-index-change` hook,
/// and the checkout resync fires on its own after a ref move, so an unfenced
/// run would execute whatever a worker planted in the shared hooks directory.
fn git_ok_fenced(dir: &Path, args: &[&str]) -> bool {
    let cancel = AtomicBool::new(false);
    crate::git_run::git_run_fenced(dir, args, &bounded_git_read_policy(), &cancel).is_success()
}

fn git_ok_with_policy(dir: &Path, args: &[&str], policy: &crate::git_run::GitPolicy) -> bool {
    let cancel = AtomicBool::new(false);
    crate::git_run::git_run(dir, args, policy, &cancel).is_success()
}

/// Typed `git merge-base --is-ancestor`: `Some(true)` on exit 0, `Some(false)`
/// on exit 1 (the one valid negative), `None` for anything else (spawn
/// failure, bad object, repository/permission error). Callers choosing a
/// destructive branch must treat `None` as unknown, never as "not an ancestor".
pub fn git_is_ancestor(dir: &Path, ancestor: &str, descendant: &str) -> Option<bool> {
    git_is_ancestor_with_policy(dir, ancestor, descendant, &bounded_git_read_policy())
}

fn git_is_ancestor_with_policy(
    dir: &Path,
    ancestor: &str,
    descendant: &str,
    policy: &crate::git_run::GitPolicy,
) -> Option<bool> {
    let cancel = AtomicBool::new(false);
    let outcome = crate::git_run::git_run(
        dir,
        &["merge-base", "--is-ancestor", ancestor, descendant],
        policy,
        &cancel,
    );
    match outcome {
        crate::git_run::GitOutcome::Exit { code: Some(1), .. } => Some(false),
        crate::git_run::GitOutcome::EmptyOk
        | crate::git_run::GitOutcome::Exit { code: Some(0), .. } => Some(true),
        other => {
            tracing::debug!(
                target: "thegn::git",
                command = "merge-base",
                outcome = git_outcome_class(&other),
                "bounded git ancestor check failed"
            );
            None
        }
    }
}

/// The machine's hostname, used for host identity in pairing tickets and
/// daemon server labels.
///
/// Callers used to read `/proc/sys/kernel/hostname` directly, which simply
/// failed off Linux — so every macOS and Windows box reported itself as
/// `localhost`, and a pairing ticket advertising `localhost` is one no other
/// machine can reach. Each candidate is trimmed and skipped when blank, so an
/// empty kernel hostname falls through to the env vars rather than winning.
///
/// The per-OS split matches [`crate::activity`]'s: Linux reads `/proc`
/// directly, everything else goes through `sysinfo` — which this crate only
/// depends on off Linux (see its `Cargo.toml`), so the `/proc` arm is required,
/// not merely an optimisation.
pub fn hostname() -> String {
    pick_hostname([
        platform_hostname(),
        std::env::var("HOSTNAME").ok(),
        std::env::var("COMPUTERNAME").ok(), // Windows
    ])
}

/// First non-blank candidate, trimmed, else `localhost`. Split out so the
/// precedence and the blank-skipping are unit-testable: the platform source
/// can't be made to fail on demand, and "quietly said localhost" is exactly
/// the bug this function exists to prevent.
fn pick_hostname(candidates: [Option<String>; 3]) -> String {
    candidates
        .into_iter()
        .flatten()
        .map(|s| s.trim().to_string())
        .find(|s| !s.is_empty())
        .unwrap_or_else(|| "localhost".into())
}

#[cfg(target_os = "linux")]
fn platform_hostname() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/hostname").ok()
}

#[cfg(not(target_os = "linux"))]
fn platform_hostname() -> Option<String> {
    sysinfo::System::host_name().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_stdout_deadline_uses_the_read_budget_for_worktree_lists() {
        assert_eq!(
            git_stdout_deadline(&WORKTREE_LIST_Z),
            crate::git_run::READ_DEADLINE
        );
        assert_eq!(
            git_stdout_deadline(&["rev-parse", "--git-common-dir"]),
            crate::git_run::IDENTITY_DEADLINE
        );
    }

    /// Two worktrees whose paths differ only in invalid UTF-8 bytes once shared
    /// one lossy rendering (`/w/\u{FFFD}/main`), so they resolved to one provider
    /// id and one remote sandbox (THE-3365).
    #[cfg(unix)]
    #[test]
    fn non_utf8_worktrees_get_distinct_provider_ids() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let a = Path::new(OsStr::from_bytes(b"/w/\xff/main"));
        let b = Path::new(OsStr::from_bytes(b"/w/\xfe/main"));
        let lossy = Path::new("/w/\u{FFFD}/main");
        assert_ne!(path_short_hash(a, 12), path_short_hash(b, 12));
        assert_ne!(path_short_hash(a, 12), path_short_hash(lossy, 12));
        for template in [
            "",
            "{hash}",
            "{slug}",
            "{repo}-{slug}",
            "{worktree}",
            "{repo}-{worktree}",
        ] {
            let ia = crate::envbuild::effective_provider_id(template, a, Some("repo"));
            let ib = crate::envbuild::effective_provider_id(template, b, Some("repo"));
            let il = crate::envbuild::effective_provider_id(template, lossy, Some("repo"));
            assert_ne!(ia, ib, "template {template:?}");
            assert_ne!(ia, il, "template {template:?}");
            let legacy_a = crate::envbuild::legacy_effective_provider_id(template, a, Some("repo"));
            let legacy_b = crate::envbuild::legacy_effective_provider_id(template, b, Some("repo"));
            assert_ne!(legacy_a, legacy_b, "legacy template {template:?}");
        }
        // A UTF-8 path keeps its exact pre-fix digest, so live sandboxes keep
        // their ids.
        let utf8 = Path::new("/w/x/main");
        assert_eq!(path_short_hash(utf8, 12), short_hash("/w/x/main", 12));
    }

    #[test]
    fn file_identity_changes_when_a_file_is_replaced_in_place() {
        // THE-3367: the DB open memo keys verification on this identity, so a
        // state DB restored from backup over the live path must not keep the
        // old identity (it did on Windows when identity was path-only).
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("state.db");
        let backup = dir.path().join("backup.db");
        std::fs::write(&live, b"live").unwrap();
        std::fs::write(&backup, b"backup").unwrap();
        let before = file_identity(&live).unwrap();
        assert_eq!(file_identity(&live).as_deref(), Some(before.as_str()));
        std::fs::rename(&backup, &live).unwrap();
        let after = file_identity(&live).unwrap();
        assert_ne!(before, after, "a replaced file needs a fresh identity");
        // Directories still have an identity (callers key directories too).
        assert!(file_identity(dir.path()).is_some());
        assert!(file_identity(&dir.path().join("absent")).is_none());
    }

    #[test]
    fn mutation_lock_queue_is_fifo_and_scales_wait_to_position() {
        let queue = Arc::new(GitLockQueueEntry {
            state: Mutex::new(GitLockQueue {
                next: 0,
                waiting: Vec::new(),
            }),
            changed: Condvar::new(),
        });
        let key = PathBuf::from("queue-test-repository");
        let map = GIT_LOCK_QUEUES.get_or_init(|| Mutex::new(HashMap::new()));
        map.lock().unwrap().insert(key.clone(), Arc::clone(&queue));
        let (first, first_budget) =
            GitLockQueueTicket::acquire(&key, Duration::from_secs(1), None).unwrap();
        assert_eq!(first_budget, Duration::from_secs(1));

        let second_key = key.clone();
        let (second_sender, second_receiver) = std::sync::mpsc::channel();
        let second = std::thread::spawn(move || {
            let (ticket, budget) =
                GitLockQueueTicket::acquire(&second_key, Duration::from_secs(1), None).unwrap();
            second_sender.send((ticket, budget)).unwrap();
        });
        let wait_deadline = Instant::now() + Duration::from_secs(1);
        while queue.state.lock().unwrap().waiting.len() < 2 && Instant::now() < wait_deadline {
            std::thread::yield_now();
        }
        assert!(queue.state.lock().unwrap().waiting.len() >= 2);
        let third_key = key.clone();
        let (third_sender, third_receiver) = std::sync::mpsc::channel();
        let third = std::thread::spawn(move || {
            let (ticket, budget) =
                GitLockQueueTicket::acquire(&third_key, Duration::from_secs(1), None).unwrap();
            third_sender.send((ticket, budget)).unwrap();
        });
        let wait_deadline = Instant::now() + Duration::from_secs(1);
        while queue.state.lock().unwrap().waiting.len() < 3 && Instant::now() < wait_deadline {
            std::thread::yield_now();
        }
        assert!(queue.state.lock().unwrap().waiting.len() >= 3);

        drop(first);
        let (second_ticket, second_budget) = second_receiver
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        assert_eq!(second_budget, Duration::from_secs(2));
        assert!(
            third_receiver.try_recv().is_err(),
            "the third waiter must remain behind the second"
        );
        drop(second_ticket);
        let (_third_ticket, third_budget) =
            third_receiver.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(third_budget, Duration::from_secs(3));
        second.join().unwrap();
        third.join().unwrap();
        map.lock().unwrap().remove(&key);
    }

    #[test]
    fn executable_file_names_try_pathext_only_on_windows() {
        assert_eq!(
            executable_file_names("devcontainer", false, Some(".EXE;.CMD".as_ref())),
            vec![OsString::from("devcontainer")]
        );
        // The extensionless npm shim is a POSIX script Windows cannot spawn,
        // so a bare name is never a Windows candidate.
        assert_eq!(
            executable_file_names("devcontainer", true, Some(".EXE; .cmd ;;".as_ref())),
            vec![
                OsString::from("devcontainer.EXE"),
                OsString::from("devcontainer.cmd")
            ]
        );
        assert_eq!(
            executable_file_names("devcontainer", true, None),
            [".COM", ".EXE", ".BAT", ".CMD"]
                .map(|ext| OsString::from(format!("devcontainer{ext}")))
                .to_vec()
        );
        assert_eq!(
            executable_file_names("git.exe", true, Some(".EXE".as_ref())),
            vec![OsString::from("git.exe"), OsString::from("git.exe.EXE")]
        );
    }

    #[test]
    fn which_in_finds_the_windows_npm_cmd_shim() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        // The extensionless shim in an earlier directory must not win.
        std::fs::write(first.path().join("devcontainer"), b"#!/bin/sh\n").unwrap();
        std::fs::write(second.path().join("devcontainer.cmd"), b"@echo off\n").unwrap();
        let paths = std::env::join_paths([first.path(), second.path()]).unwrap();
        // Spelled to match the file: Linux test filesystems are case-sensitive.
        let names = executable_file_names("devcontainer", true, Some(".EXE;.cmd".as_ref()));
        assert_eq!(
            which_in(&paths, &names),
            Some(second.path().join("devcontainer.cmd"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn which_in_keeps_a_non_utf8_path_directory_byte_exact() {
        use std::os::unix::ffi::OsStrExt;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join(std::ffi::OsStr::from_bytes(b"bin-\xff"));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("devcontainer"), b"#!/bin/sh\n").unwrap();
        let paths = std::env::join_paths([&dir]).unwrap();
        let found = which_in(&paths, &executable_file_names("devcontainer", false, None))
            .expect("non-UTF-8 PATH directory searched");
        assert_eq!(found, dir.join("devcontainer"));
        assert!(found.is_file(), "discovered path must stay spawnable");
    }

    #[test]
    fn kvm_probe_opens_read_write_without_touching_the_device() {
        let synthetic_device = tempfile::NamedTempFile::new().unwrap();
        assert!(can_open_read_write(synthetic_device.path()));
    }

    #[test]
    fn path_resolvers_match_each_host_convention_and_fallback() {
        let cases = [HostOs::Linux, HostOs::MacOs, HostOs::Windows, HostOs::Other];
        for os in cases {
            let values = HashMap::from([
                ("HOME", OsString::from("/home/test")),
                ("USERPROFILE", OsString::from("C:/Users/test")),
                ("XDG_CONFIG_HOME", OsString::from("/cfg")),
                ("XDG_STATE_HOME", OsString::from("/state")),
                ("APPDATA", OsString::from("C:/roaming")),
                ("LOCALAPPDATA", OsString::from("C:/local")),
            ]);
            let lookup = |key: &str| values.get(key).cloned();
            let windows = os == HostOs::Windows;
            assert_eq!(
                home_for(os, &lookup),
                PathBuf::from(if windows {
                    "C:/Users/test"
                } else {
                    "/home/test"
                })
            );
            assert_eq!(
                home_optional_for(os, &lookup),
                Some(PathBuf::from(if windows {
                    "C:/Users/test"
                } else {
                    "/home/test"
                }))
            );
            assert_eq!(
                xdg_config_home_for(os, &lookup),
                PathBuf::from(if windows { "C:/roaming" } else { "/cfg" })
            );
            assert_eq!(
                xdg_state_home_for(os, &lookup),
                PathBuf::from(if windows { "C:/local" } else { "/state" })
            );

            let no_xdg = |key: &str| match key {
                "XDG_CONFIG_HOME" | "XDG_STATE_HOME" | "APPDATA" | "LOCALAPPDATA" => None,
                _ => lookup(key),
            };
            assert_eq!(
                xdg_config_home_for(os, &no_xdg),
                home_for(os, &no_xdg).join(if windows {
                    "AppData/Roaming"
                } else {
                    ".config"
                })
            );
            assert_eq!(
                xdg_state_home_for(os, &no_xdg),
                home_for(os, &no_xdg).join(if windows {
                    "AppData/Local"
                } else {
                    ".local/state"
                })
            );

            let no_home = |_: &str| None;
            assert_eq!(home_optional_for(os, &no_home), None);
            assert_eq!(
                home_for(os, &no_home),
                PathBuf::from(if windows { "C:\\" } else { "/" })
            );
            assert_eq!(
                xdg_config_home_for(os, &no_home),
                if windows {
                    PathBuf::from("C:\\").join("AppData").join("Roaming")
                } else {
                    PathBuf::from("/.config")
                }
            );
            assert_eq!(
                xdg_state_home_for(os, &no_home),
                if windows {
                    PathBuf::from("C:\\").join("AppData").join("Local")
                } else {
                    PathBuf::from("/.local/state")
                }
            );
        }
    }

    #[test]
    fn unix_xdg_overrides_require_a_slash_prefix_even_when_resolving_for_linux() {
        for spelling in ["C:/state", "\\state"] {
            let env = |key: &str| match key {
                "HOME" => Some(OsString::from("/home/test")),
                "XDG_STATE_HOME" => Some(OsString::from(spelling)),
                _ => None,
            };
            assert_eq!(
                xdg_state_home_for(HostOs::Linux, &env),
                PathBuf::from("/home/test/.local/state"),
                "invalid Unix XDG spelling {spelling:?} must fall back on every build host"
            );
        }
    }

    #[test]
    fn path_resolver_wrappers_match_the_real_environment() {
        let _env = crate::testenv::ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        assert_eq!(home(), home_for(host_os(), &env_os));
        assert_eq!(home_optional(), home_optional_for(host_os(), &env_os));
        assert_eq!(xdg_config_home(), xdg_config_home_for(host_os(), &env_os));
        assert_eq!(xdg_state_home(), xdg_state_home_for(host_os(), &env_os));
        assert_eq!(thegn_config_dir(), thegn_config_dir_for(host_os(), &env_os));
    }

    #[test]
    fn thegn_config_dir_for_honours_only_absolute_overrides() {
        let absolute = std::env::temp_dir().join("thegn-dev-config");
        let absolute_os = absolute.clone().into_os_string();
        for os in [HostOs::Linux, HostOs::MacOs, HostOs::Windows, HostOs::Other] {
            let base = |key: &str| match key {
                "HOME" => Some(OsString::from("/home/test")),
                "USERPROFILE" => Some(OsString::from("C:/Users/test")),
                "XDG_CONFIG_HOME" => Some(OsString::from("/cfg")),
                "APPDATA" => Some(OsString::from("C:/roaming")),
                _ => None,
            };
            let default = xdg_config_home_for(os, &base).join("thegn");
            assert_eq!(thegn_config_dir_for(os, &base), default);
            assert_eq!(ignored_thegn_config_dir_for(&base), None);

            let set = |key: &str| {
                if key == THEGN_CONFIG_DIR_ENV {
                    Some(absolute_os.clone())
                } else {
                    base(key)
                }
            };
            assert_eq!(thegn_config_dir_for(os, &set), absolute);
            assert_eq!(ignored_thegn_config_dir_for(&set), None);

            let relative = |key: &str| {
                if key == THEGN_CONFIG_DIR_ENV {
                    Some(OsString::from("dev/config"))
                } else {
                    base(key)
                }
            };
            assert_eq!(thegn_config_dir_for(os, &relative), default);
            assert_eq!(
                ignored_thegn_config_dir_for(&relative),
                Some(PathBuf::from("dev/config"))
            );

            let empty = |key: &str| {
                if key == THEGN_CONFIG_DIR_ENV {
                    Some(OsString::new())
                } else {
                    base(key)
                }
            };
            assert_eq!(thegn_config_dir_for(os, &empty), default);
            assert_eq!(ignored_thegn_config_dir_for(&empty), None);
        }
        let windows = |key: &str| (key == "APPDATA").then(|| OsString::from("C:/roaming"));
        assert_eq!(
            thegn_config_dir_for(HostOs::Windows, &windows),
            PathBuf::from("C:/roaming").join("thegn")
        );
    }

    #[test]
    fn thegn_config_dir_wrapper_reads_the_environment() {
        let absolute = std::env::temp_dir().join("thegn-wrapper-config");
        let absolute_str = absolute.to_str().expect("temp dir is UTF-8").to_string();
        {
            let _env =
                crate::testenv::EnvGuard::set(&[(THEGN_CONFIG_DIR_ENV, absolute_str.as_str())]);
            assert_eq!(thegn_config_dir(), absolute);
        }
        let _env = crate::testenv::EnvGuard::set(&[(THEGN_CONFIG_DIR_ENV, "relative/config")]);
        assert_eq!(thegn_config_dir(), xdg_config_home().join("thegn"));
        // The warning fires once; a second call takes the already-warned path.
        assert_eq!(thegn_config_dir(), xdg_config_home().join("thegn"));
    }

    #[test]
    fn thegn_dir_for_ignores_empty_override_and_honours_nonempty_precedence() {
        let home = |key: &str| match key {
            "HOME" => Some(OsString::from("/home/test")),
            "THEGN_DIR" => Some(OsString::new()),
            _ => None,
        };
        assert_eq!(
            thegn_dir_for(HostOs::Linux, &home),
            PathBuf::from("/home/test/.thegn")
        );

        let override_dir = PathBuf::from("/tmp/thegn-instance");
        let set = |key: &str| {
            if key == "THEGN_DIR" {
                Some(override_dir.clone().into_os_string())
            } else {
                home(key)
            }
        };
        assert_eq!(thegn_dir_for(HostOs::Linux, &set), override_dir);
    }

    #[test]
    fn thegn_state_dir_beats_xdg_state_home() {
        let env = |key: &str| match key {
            "THEGN_STATE_DIR" => Some(OsString::from("/dev/state")),
            "XDG_STATE_HOME" => Some(OsString::from("/stable/state")),
            "HOME" => Some(OsString::from("/home/x")),
            _ => None,
        };
        assert_eq!(
            xdg_state_home_for(HostOs::Linux, &env),
            PathBuf::from("/dev/state")
        );
        // Relative or empty values are ignored; XDG is the unselected fallback.
        for bad in ["relative/state", ""] {
            let env = |key: &str| match key {
                "THEGN_STATE_DIR" => Some(OsString::from(bad)),
                "XDG_STATE_HOME" => Some(OsString::from("/stable/state")),
                _ => None,
            };
            assert_eq!(
                xdg_state_home_for(HostOs::Linux, &env),
                PathBuf::from("/stable/state")
            );
        }
    }

    #[test]
    fn thegn_state_dir_override_is_validated_per_target_os() {
        let env = |key: &str| match key {
            "THEGN_STATE_DIR" => Some(OsString::from(r"C:\dev\state")),
            "LOCALAPPDATA" => Some(OsString::from(r"C:\stable\local")),
            "USERPROFILE" => Some(OsString::from(r"C:\Users\x")),
            _ => None,
        };
        assert_eq!(
            xdg_state_home_for(HostOs::Windows, &env),
            PathBuf::from(r"C:\dev\state")
        );
        for good in [r"C:/dev/state", r"\\host\share\state"] {
            let env = |key: &str| (key == "THEGN_STATE_DIR").then(|| OsString::from(good));
            assert_eq!(
                xdg_state_home_for(HostOs::Windows, &env),
                PathBuf::from(good)
            );
        }
        // A Unix spelling is not absolute on Windows; LOCALAPPDATA is the fallback.
        let env = |key: &str| match key {
            "THEGN_STATE_DIR" => Some(OsString::from("/dev/state")),
            "LOCALAPPDATA" => Some(OsString::from(r"C:\stable\local")),
            _ => None,
        };
        assert_eq!(
            xdg_state_home_for(HostOs::Windows, &env),
            PathBuf::from(r"C:\stable\local")
        );
        // A drive-qualified spelling is not absolute on Unix.
        let env = |key: &str| match key {
            "THEGN_STATE_DIR" => Some(OsString::from(r"C:\dev\state")),
            "XDG_STATE_HOME" => Some(OsString::from("/stable/state")),
            _ => None,
        };
        assert_eq!(
            xdg_state_home_for(HostOs::Linux, &env),
            PathBuf::from("/stable/state")
        );
    }

    #[test]
    fn instance_cache_and_data_roots_need_a_valid_absolute_override() {
        let env = |key: &str| match key {
            "THEGN_CACHE_DIR" => Some(OsString::from("/dev/cache")),
            "THEGN_DATA_DIR" => Some(OsString::from("relative/data")),
            "XDG_CACHE_HOME" => Some(OsString::from("/stable/cache")),
            _ => None,
        };
        assert_eq!(
            instance_root_for(HostOs::Linux, &env, THEGN_CACHE_DIR_ENV),
            Some(PathBuf::from("/dev/cache"))
        );
        assert_eq!(
            instance_root_for(HostOs::Linux, &env, THEGN_DATA_DIR_ENV),
            None
        );
        assert_eq!(
            instance_root_for(HostOs::Windows, &env, THEGN_CACHE_DIR_ENV),
            None
        );
    }

    #[test]
    fn xdg_state_home_resolves_without_panicking() {
        let _env = crate::testenv::EnvGuard::unset(&["THEGN_STATE_DIR", "XDG_STATE_HOME"]);
        let expected = if cfg!(windows) {
            std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|| home().join("AppData").join("Local"))
        } else {
            home().join(".local/state")
        };
        assert_eq!(xdg_state_home(), expected);
    }

    #[test]
    fn nextest_ambient_state_home_is_isolated() {
        let _lock = crate::testenv::ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if std::env::var_os("NEXTEST").is_some() {
            assert_ne!(
                xdg_state_home(),
                home().join(".local/state"),
                "THE-744: nextest did not isolate XDG_STATE_HOME"
            );
        }
    }

    #[test]
    fn git_write_epoch_advances_on_scope_drop_and_lock_release() {
        let before = git_write_epoch();
        {
            let _w = GitWriteScope::begin();
            assert_eq!(git_write_epoch(), before, "advances on drop, not begin");
        }
        assert!(git_write_epoch() > before);
        let tmp = std::env::temp_dir().join(format!("tg-epoch-{}", std::process::id()));
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join(".git")).unwrap();
        let mid = git_write_epoch();
        drop(try_lock_git_mutations(&tmp).unwrap());
        assert!(git_write_epoch() > mid, "releasing the lock marks a write");
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn git_is_ancestor_is_tri_state() {
        let td = tempfile::tempdir().unwrap();
        let d = td.path();
        let g = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(d)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@e",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .status()
                .unwrap()
                .success();
            assert!(ok, "{args:?}");
        };
        g(&["init", "-q", "-b", "main"]);
        g(&["commit", "-q", "--allow-empty", "-m", "a"]);
        g(&["branch", "a"]);
        g(&["commit", "-q", "--allow-empty", "-m", "b"]);
        assert_eq!(git_is_ancestor(d, "a", "HEAD"), Some(true));
        assert_eq!(git_is_ancestor(d, "HEAD", "a"), Some(false));
        // Unknown objects and non-repositories are Unknown, never "No".
        assert_eq!(git_is_ancestor(d, "nosuchref", "HEAD"), None);
        let plain = tempfile::tempdir().unwrap();
        assert_eq!(git_is_ancestor(plain.path(), "a", "HEAD"), None);
    }

    #[test]
    fn have_caches_positive_probe_results() {
        let cache = Mutex::new(HashMap::new());
        let probes = std::sync::atomic::AtomicUsize::new(0);
        assert!(cached_have(&cache, "tool", |_| {
            probes.fetch_add(1, Ordering::Relaxed);
            Some("/bin/tool".to_string())
        }));
        assert!(cached_have(&cache, "tool", |_| {
            probes.fetch_add(1, Ordering::Relaxed);
            None
        }));
        assert_eq!(probes.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn have_reprobes_a_miss_and_caches_a_later_hit() {
        let cache = Mutex::new(HashMap::new());
        let probes = std::sync::atomic::AtomicUsize::new(0);
        assert!(!cached_have(&cache, "tool", |_| {
            probes.fetch_add(1, Ordering::Relaxed);
            None
        }));
        assert!(cached_have(&cache, "tool", |_| {
            probes.fetch_add(1, Ordering::Relaxed);
            Some("/bin/tool".to_string())
        }));
        assert!(cached_have(&cache, "tool", |_| {
            probes.fetch_add(1, Ordering::Relaxed);
            None
        }));
        assert_eq!(probes.load(Ordering::Relaxed), 2);
        assert_eq!(
            cache.lock().unwrap().get("tool"),
            Some(&Some("/bin/tool".to_string()))
        );
    }

    #[test]
    fn have_cache_handles_concurrent_probes() {
        let cache = Arc::new(Mutex::new(HashMap::new()));
        let start = Arc::new(std::sync::Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let cache = Arc::clone(&cache);
                let start = Arc::clone(&start);
                std::thread::spawn(move || {
                    start.wait();
                    cached_have(cache.as_ref(), "tool", |_| Some("/bin/tool".to_string()))
                })
            })
            .collect();
        for thread in threads {
            assert!(thread.join().unwrap());
        }
        assert_eq!(
            cache.lock().unwrap().get("tool"),
            Some(&Some("/bin/tool".to_string()))
        );

        // Once the racing threads have settled, the entry is authoritative:
        // a further lookup is served from the cache and never probes. (The
        // race itself may probe more than once — the lock is released between
        // the read and the insert — which is safe because every racer computes
        // the same value.)
        let probes = std::sync::atomic::AtomicUsize::new(0);
        assert!(cached_have(cache.as_ref(), "tool", |_| {
            probes.fetch_add(1, Ordering::Relaxed);
            None
        }));
        assert_eq!(probes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn have_cache_recovers_from_a_poisoned_lock() {
        let cache = Arc::new(Mutex::new(HashMap::new()));
        let poisoned = Arc::clone(&cache);
        let thread = std::thread::spawn(move || {
            let _guard = poisoned.lock().unwrap();
            panic!("poison the test cache");
        });
        assert!(thread.join().is_err());
        assert!(cached_have(cache.as_ref(), "tool", |_| Some(
            "/bin/tool".to_string()
        )));
    }

    /// A poison flag is sticky: `PoisonError::into_inner` hands back the data
    /// but never clears it, so every later `lock()` also returns `Err`. If a
    /// poisoned lock disabled the cache, ONE unrelated panic would permanently
    /// revert `have()` to walking `PATH` on every call — the exact cost this
    /// cache exists to remove. The only work done under this lock is `get` and
    /// `insert` on a `HashMap<String, Option<String>>`, neither of which can
    /// leave a logically wrong value behind, so the entries stay trustworthy.
    #[test]
    fn a_poisoned_cache_keeps_serving_its_positive_entries() {
        let cache = Arc::new(Mutex::new(HashMap::from([(
            "tool".to_string(),
            Some("/bin/tool".to_string()),
        )])));
        let poisoned = Arc::clone(&cache);
        let thread = std::thread::spawn(move || {
            let _guard = poisoned.lock().unwrap();
            panic!("poison a cache containing a positive entry");
        });
        assert!(thread.join().is_err());
        assert!(cache.lock().is_err(), "the lock must really be poisoned");

        // The cached hit is still served, and the probe is never consulted.
        let probes = std::sync::atomic::AtomicUsize::new(0);
        assert!(cached_have(cache.as_ref(), "tool", |_| {
            probes.fetch_add(1, Ordering::Relaxed);
            None
        }));
        assert_eq!(probes.load(Ordering::Relaxed), 0);

        // A miss on a poisoned cache still re-probes and can still be filled.
        assert!(cached_have(cache.as_ref(), "other", |_| Some(
            "/bin/other".to_string()
        )));
        assert!(cached_have(cache.as_ref(), "other", |_| None));
    }

    #[cfg(unix)]
    #[test]
    fn bounded_stdout_handles_idle_and_oversized_injected_children() {
        let mut idle = Command::new("/bin/sh");
        idle.args(["-c", "exit 0"]);
        assert!(
            bounded_stdout_with(32, crate::git_run::IDENTITY_DEADLINE, test_lane(4), || idle)
                .unwrap()
                .is_empty()
        );

        let mut oversized = Command::new("/bin/sh");
        oversized.args(["-c", "head -c 128 /dev/zero"]);
        let error =
            bounded_stdout_with(32, crate::git_run::IDENTITY_DEADLINE, test_lane(4), || {
                oversized
            })
            .unwrap_err();
        assert!(error.contains("exceeded its bound"));
    }

    #[cfg(unix)]
    #[test]
    fn worktree_list_runner_uses_read_deadline_and_its_own_lane() {
        let list_lane = test_lane(1);
        let mut listing = Command::new("/bin/sh");
        listing.args(["-c", "sleep 2.2; printf listed"]);
        assert_eq!(
            bounded_stdout_with(
                crate::git_run::LIST_STDOUT_CAP,
                git_stdout_deadline(&WORKTREE_LIST_Z),
                list_lane,
                || listing
            )
            .unwrap(),
            b"listed"
        );
        assert!(git_stdout_deadline(&WORKTREE_LIST_Z) > crate::git_run::IDENTITY_DEADLINE);

        let list_budget = list_lane.acquire(Duration::ZERO).unwrap();
        assert!(identity_lane().acquire(Duration::ZERO).is_ok());
        drop(list_budget);
    }

    #[cfg(unix)]
    #[test]
    fn bounded_stdout_cleans_a_child_that_holds_stdout_after_exit() {
        let mut holding = Command::new("/bin/sh");
        holding.args(["-c", "(sleep 10) & exit 0"]);
        let error =
            bounded_stdout_with(32, crate::git_run::IDENTITY_DEADLINE, test_lane(4), || {
                holding
            })
            .unwrap_err();
        assert!(error.contains("reader") || error.contains("time bound"));
    }

    /// A test-owned lane. The production lane is process-wide, so asserting
    /// on it makes every identity test in the same process (`cargo llvm-cov
    /// -p thegn-core --lib` runs them all in ONE process) contend with these
    /// assertions.
    fn test_lane(slots: usize) -> &'static IdentityCaptureLane {
        Box::leak(Box::new(IdentityCaptureLane::new(slots)))
    }

    #[test]
    fn capture_lane_is_finite_and_reclaims_completed_slots() {
        let lane = test_lane(2);
        let first = lane.acquire(Duration::ZERO).unwrap();
        let second = lane.acquire(Duration::ZERO).unwrap();
        assert!(lane.acquire(Duration::ZERO).is_err());
        drop(first);
        assert!(lane.acquire(Duration::ZERO).is_ok());
        drop(second);
    }

    #[test]
    fn capture_lane_waits_for_a_slot_instead_of_refusing_a_concurrent_caller() {
        // The regression: three concurrent creates (wizard + tracker dispatch
        // + autopilot) used to make the third caller fail instantly.
        let lane = test_lane(1);
        let held = lane.acquire(Duration::ZERO).unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(held);
        });
        let waited = lane.acquire(Duration::from_secs(5));
        assert!(waited.is_ok(), "a queued caller must wait, not be refused");
        releaser.join().unwrap();
    }

    #[test]
    fn withheld_slots_degrade_throughput_and_never_brick_the_lane() {
        let lane = test_lane(1);
        let leaked = lane.acquire(Duration::ZERO).unwrap();
        leaked.withhold_slot();
        drop(leaked);
        // The slot stays withheld: a possibly-live child may still hold the
        // pipe, so capacity is not handed out immediately...
        assert!(lane.acquire(Duration::ZERO).is_err());
        // ...but it is accounted separately and reclaimed by time, so the lane
        // recovers without a process restart.
        {
            let mut state = lane.state.lock().unwrap();
            state.withheld.clear();
            state
                .withheld
                .push(Instant::now() + Duration::from_millis(50));
        }
        assert!(
            lane.acquire(Duration::from_secs(5)).is_ok(),
            "a withheld slot must be reclaimed after its retention"
        );
    }

    #[cfg(unix)]
    fn identity_run(
        end: thegn_proc::End,
        group: thegn_proc::GroupState,
        leader: thegn_proc::Leader,
        stdout_eof: bool,
    ) -> thegn_proc::Run {
        thegn_proc::Run {
            end,
            group,
            leader,
            leader_exited_first: true,
            idle_expired: false,
            stdout: thegn_proc::Capture {
                bytes: b"abc".to_vec(),
                total: 3,
                eof: stdout_eof,
                ..Default::default()
            },
            stderr: thegn_proc::Capture::default(),
            containment: thegn_proc::Containment::ProcessGroup,
        }
    }

    #[cfg(unix)]
    fn identity_ok_status() -> std::process::ExitStatus {
        std::os::unix::process::ExitStatusExt::from_raw(0)
    }

    #[cfg(unix)]
    fn identity_failed_status() -> std::process::ExitStatus {
        std::os::unix::process::ExitStatusExt::from_raw(3 << 8)
    }

    #[cfg(unix)]
    #[test]
    fn identity_outcome_accepts_only_a_drained_eof_success() {
        let clean = identity_run(
            thegn_proc::End::LeaderExited,
            thegn_proc::GroupState::Drained,
            thegn_proc::Leader::Reaped(identity_ok_status()),
            true,
        );
        assert_eq!(identity_outcome(clean), (Ok(b"abc".to_vec()), false));

        let open_pipe = identity_run(
            thegn_proc::End::LeaderExited,
            thegn_proc::GroupState::Drained,
            thegn_proc::Leader::Reaped(identity_ok_status()),
            false,
        );
        let (result, withhold) = identity_outcome(open_pipe);
        assert!(result.unwrap_err().contains("open pipe"));
        assert!(!withhold);

        let descendants = identity_run(
            thegn_proc::End::LeaderExited,
            thegn_proc::GroupState::Terminated,
            thegn_proc::Leader::Reaped(identity_ok_status()),
            true,
        );
        let (result, withhold) = identity_outcome(descendants);
        assert!(result.unwrap_err().contains("descendants"));
        assert!(!withhold);
    }

    #[cfg(unix)]
    #[test]
    fn identity_outcome_fails_closed_and_withholds_unsettled_runs() {
        let survivors = identity_run(
            thegn_proc::End::TimedOut,
            thegn_proc::GroupState::Survivors,
            thegn_proc::Leader::Reaped(identity_failed_status()),
            false,
        );
        let (result, withhold) = identity_outcome(survivors);
        assert!(result.is_err());
        assert!(withhold);

        let detached = identity_run(
            thegn_proc::End::LeaderExited,
            thegn_proc::GroupState::Drained,
            thegn_proc::Leader::Detached,
            true,
        );
        let (result, withhold) = identity_outcome(detached);
        assert!(result.unwrap_err().contains("not reaped"));
        assert!(withhold);

        let reap_failed = identity_run(
            thegn_proc::End::LeaderExited,
            thegn_proc::GroupState::Drained,
            thegn_proc::Leader::ReapFailed(std::io::Error::other("x")),
            true,
        );
        let (result, withhold) = identity_outcome(reap_failed);
        assert!(result.is_err());
        assert!(withhold);

        let supervise = identity_run(
            thegn_proc::End::Supervise(std::io::Error::other("x")),
            thegn_proc::GroupState::Unknown,
            thegn_proc::Leader::Reaped(identity_failed_status()),
            false,
        );
        let (result, withhold) = identity_outcome(supervise);
        assert!(result.unwrap_err().contains("could not be supervised"));
        assert!(withhold);

        let terminated = identity_run(
            thegn_proc::End::TimedOut,
            thegn_proc::GroupState::Terminated,
            thegn_proc::Leader::Reaped(identity_failed_status()),
            false,
        );
        let (result, withhold) = identity_outcome(terminated);
        assert!(result.is_err());
        assert!(!withhold);
    }

    #[cfg(unix)]
    #[test]
    fn identity_outcome_keeps_the_legacy_messages() {
        let cancelled = identity_run(
            thegn_proc::End::Cancelled,
            thegn_proc::GroupState::Terminated,
            thegn_proc::Leader::Reaped(identity_failed_status()),
            false,
        );
        assert!(
            identity_outcome(cancelled)
                .0
                .unwrap_err()
                .contains("cancelled")
        );

        let output_limit = identity_run(
            thegn_proc::End::OutputLimit(thegn_proc::Which::Stdout),
            thegn_proc::GroupState::Terminated,
            thegn_proc::Leader::Reaped(identity_failed_status()),
            false,
        );
        assert!(
            identity_outcome(output_limit)
                .0
                .unwrap_err()
                .contains("exceeded its bound")
        );

        let timeout = identity_run(
            thegn_proc::End::TimedOut,
            thegn_proc::GroupState::Terminated,
            thegn_proc::Leader::Reaped(identity_failed_status()),
            false,
        );
        assert!(
            identity_outcome(timeout)
                .0
                .unwrap_err()
                .contains("time bound")
        );

        let nonzero = identity_run(
            thegn_proc::End::LeaderExited,
            thegn_proc::GroupState::Drained,
            thegn_proc::Leader::Reaped(identity_failed_status()),
            true,
        );
        assert!(
            identity_outcome(nonzero)
                .0
                .unwrap_err()
                .starts_with("git exited with")
        );

        let spawn = identity_run(
            thegn_proc::End::Spawn(std::io::Error::from(std::io::ErrorKind::NotFound)),
            thegn_proc::GroupState::Unknown,
            thegn_proc::Leader::NotSpawned,
            false,
        );
        let (result, withhold) = identity_outcome(spawn);
        assert!(result.is_err());
        assert!(!withhold);
    }

    #[cfg(unix)]
    #[test]
    fn identity_probe_clean_run_returns_stdout_and_releases_the_slot() {
        let lane = test_lane(1);
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf ok"]);
        assert_eq!(
            bounded_stdout_with(32, crate::git_run::IDENTITY_DEADLINE, lane, || command).unwrap(),
            b"ok"
        );
        assert!(lane.acquire(Duration::ZERO).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn identity_probe_deadline_ends_a_hung_child() {
        let lane = test_lane(1);
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 30"]);
        let started = Instant::now();
        let error = bounded_stdout_with(32, crate::git_run::IDENTITY_DEADLINE, lane, || command)
            .unwrap_err();
        assert!(error.contains("time bound"));
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(lane.acquire(Duration::ZERO).is_ok());
    }

    #[test]
    fn with_program_keeps_arguments_environment_and_directory() {
        let mut command = Command::new("/stale/git");
        command
            .args(["-C", "/repo", "status"])
            .env("THEGN_WITH_PROGRAM_SET", "1")
            .env_remove("GIT_DIR")
            .current_dir("/tmp");
        let fresh = with_program(&command, "/fresh/git");
        assert_eq!(fresh.get_program(), "/fresh/git");
        assert!(fresh.get_args().eq(command.get_args()));
        assert!(fresh.get_envs().eq(command.get_envs()));
        assert_eq!(fresh.get_current_dir(), Some(Path::new("/tmp")));
    }

    #[test]
    fn identity_probe_spawn_failure_releases_the_slot() {
        let lane = test_lane(1);
        let command = Command::new("thegn-no-such-binary-729c");
        assert!(
            bounded_stdout_with(32, crate::git_run::IDENTITY_DEADLINE, lane, || command).is_err()
        );
        assert!(lane.acquire(Duration::ZERO).is_ok());
    }

    #[test]
    fn strips_the_linux_deleted_marker() {
        assert_eq!(
            strip_deleted_exe_marker(Path::new("/opt/thegn/bin/thegn (deleted)")),
            Some(PathBuf::from("/opt/thegn/bin/thegn"))
        );
        // Unmarked paths are left alone — the caller keeps its own value.
        assert_eq!(
            strip_deleted_exe_marker(Path::new("/opt/thegn/bin/thegn")),
            None
        );
        // The marker only counts as a suffix, never mid-path.
        assert_eq!(
            strip_deleted_exe_marker(Path::new("/opt/x (deleted)/thegn")),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn strips_the_deleted_marker_from_a_non_utf8_path() {
        use std::os::unix::ffi::OsStrExt;
        let raw = std::ffi::OsStr::from_bytes(b"/opt/caf\xe9/thegn (deleted)");
        assert_eq!(
            strip_deleted_exe_marker(Path::new(raw)),
            Some(PathBuf::from(std::ffi::OsStr::from_bytes(
                b"/opt/caf\xe9/thegn"
            )))
        );
    }

    #[test]
    fn resolve_exe_path_prefers_the_live_path() {
        let live = PathBuf::from("/opt/thegn/bin/thegn");
        assert_eq!(
            resolve_exe_path(Some(live.clone()), |_| true),
            Some(live),
            "an existing path must be returned untouched"
        );
    }

    #[test]
    fn resolve_exe_path_recovers_a_rebuilt_binary() {
        // The bug: a live host whose binary was rebuilt in place reads back
        // `<path> (deleted)`, which no longer exists, so every self-spawn
        // ENOENTs. The replacement at the stripped path is the recovery.
        let raw = PathBuf::from("/opt/thegn/bin/thegn (deleted)");
        let real = PathBuf::from("/opt/thegn/bin/thegn");
        let resolved = resolve_exe_path(Some(raw), |p| p == real);
        assert_eq!(resolved, Some(real));
    }

    #[test]
    fn resolve_exe_path_keeps_a_genuine_deleted_suffix() {
        // A binary really named `... (deleted)` and present on disk must win
        // over the strip, or we would rewrite a valid path out from under the
        // caller.
        let odd = PathBuf::from("/opt/thegn/bin/thegn (deleted)");
        assert_eq!(resolve_exe_path(Some(odd.clone()), |p| p == odd), Some(odd));
    }

    #[test]
    fn resolve_exe_path_gives_up_when_nothing_exists() {
        // Binary deleted outright with no replacement: no path to offer, so
        // callers fall back to a bare `thegn` on PATH rather than spawn a
        // path that cannot work.
        assert_eq!(
            resolve_exe_path(Some(PathBuf::from("/gone/thegn (deleted)")), |_| false),
            None
        );
        assert_eq!(resolve_exe_path(None, |_| true), None);
    }

    #[test]
    fn self_exe_str_is_a_usable_program_name() {
        // In-process the test binary exists, so this is the live path; the
        // contract that matters is that it is never empty and never carries
        // the marker into a `Command`.
        let exe = self_exe_str();
        assert!(!exe.is_empty(), "self_exe_str must never be empty");
        assert!(
            !exe.ends_with(DELETED_EXE_MARKER),
            "the deleted marker must never reach Command::new: {exe:?}"
        );
    }

    #[test]
    fn hostname_is_non_empty_and_trimmed() {
        let h = hostname();
        assert!(!h.is_empty(), "hostname must never be empty");
        assert_eq!(h, h.trim(), "hostname must not carry surrounding space");
        // The `/proc` read this replaced returned a trailing newline; a raw
        // one would corrupt the `"{host} thegn {version}"` server label.
        assert!(
            !h.contains('\n'),
            "hostname must not contain a newline: {h:?}"
        );
    }

    #[test]
    fn pick_hostname_prefers_the_first_real_answer_and_trims_it() {
        let s = |v: &str| Some(v.to_string());

        // The `/proc` read returns a trailing newline; it must be trimmed, not
        // spliced raw into a server label or a pairing URL.
        assert_eq!(pick_hostname([s("build-mac\n"), None, None]), "build-mac");
        // Precedence: the platform answer wins over the env fallbacks.
        assert_eq!(pick_hostname([s("real"), s("env"), s("win")]), "real");
        // A blank platform answer falls THROUGH rather than winning — an empty
        // kernel hostname must not shadow a usable $HOSTNAME.
        assert_eq!(pick_hostname([s("  \n"), s("env"), None]), "env");
        assert_eq!(pick_hostname([None, None, s("WINBOX")]), "WINBOX");
        // Nothing usable anywhere is the only case that may say localhost.
        assert_eq!(pick_hostname([None, None, None]), "localhost");
        assert_eq!(pick_hostname([s(""), s(" "), s("\t")]), "localhost");
    }

    #[test]
    fn basename_splits_both_separators() {
        assert_eq!(basename("/home/u/wt/feature-x"), "feature-x");
        assert_eq!(basename(r"C:\Users\u\wt\feature-x"), "feature-x");
        assert_eq!(basename(r"C:\Users\u/mixed\style/leaf"), "leaf");
        assert_eq!(basename("bare"), "bare");
        assert_eq!(basename(""), "");
    }

    #[test]
    fn git_common_dir_resolves_main_and_linked() {
        let tmp = std::env::temp_dir().join(format!("tg-gcd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp); // best-effort: test setup: fresh scratch dir
        // Main checkout: `.git` is a directory → it IS the common dir.
        let main = tmp.join("main");
        std::fs::create_dir_all(main.join(".git")).unwrap();
        assert_eq!(git_common_dir(&main), main.join(".git"));
        // Linked worktree: `.git` is a file → per-worktree gitdir → commondir.
        let wt_gitdir = main.join(".git/worktrees/feat");
        std::fs::create_dir_all(&wt_gitdir).unwrap();
        std::fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
        let wt = tmp.join("feat");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .unwrap();
        // `../..` from `<main>/.git/worktrees/feat` resolves to `<main>/.git`.
        assert_eq!(git_common_dir(&wt), wt_gitdir.join("../.."));
        let _ = std::fs::remove_dir_all(&tmp); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn git_lock_acquires_and_re_acquires_after_drop() {
        let tmp = std::env::temp_dir().join(format!("tg-glock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp); // best-effort: test setup: fresh scratch dir
        std::fs::create_dir_all(tmp.join(".git")).unwrap();
        let guard = try_lock_git_mutations(&tmp).unwrap();
        drop(guard); // releases (flock auto-drops); no stale lock left behind
        assert!(
            try_lock_git_mutations(&tmp).is_ok(),
            "re-acquire after drop succeeds"
        );
        let _ = std::fs::remove_dir_all(&tmp); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[cfg(unix)]
    #[test]
    fn typed_git_lock_creates_owner_only_file_and_reacquires() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let worktree = temp.path().join("repo");
        std::fs::create_dir_all(worktree.join(".git")).unwrap();

        let lock_path = worktree.join(".git/thegn-git.lock");
        let lock = try_lock_git_mutations(&worktree).unwrap();
        assert_eq!(
            std::fs::metadata(&lock_path).unwrap().permissions().mode() & 0o777,
            0o600,
            "new lock file must be owner-only"
        );
        drop(lock);
        drop(try_lock_git_mutations(&worktree).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn typed_git_lock_waits_for_another_holder() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let worktree = temp.path().join("repo");
        std::fs::create_dir_all(worktree.join(".git")).unwrap();
        let held = try_lock_git_mutations(&worktree).unwrap();
        let worker_worktree = worktree.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let acquired = try_lock_git_mutations(&worker_worktree).is_ok();
            sender.send(acquired).unwrap();
        });

        assert_eq!(
            receiver.recv_timeout(Duration::from_millis(50)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout),
            "second process-equivalent holder must wait while the lock is held"
        );
        drop(held);
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(1)),
            Ok(true),
            "second holder must acquire after release"
        );
        worker.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn typed_git_lock_within_times_out_while_held() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let worktree = temp.path().join("repo");
        std::fs::create_dir_all(worktree.join(".git")).unwrap();
        let held = try_lock_git_mutations(&worktree).unwrap();
        let worker_worktree = worktree.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result =
                try_lock_git_mutations_within(&worker_worktree, Duration::from_millis(100))
                    .map(|_| ())
                    .map_err(|error| error.kind());
            sender.send(result).unwrap();
        });

        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(5)).unwrap(),
            Err(std::io::ErrorKind::TimedOut),
            "bounded acquisition must time out instead of waiting forever"
        );
        drop(held);
        worker.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn typed_git_lock_within_cancellable_stops_waiting_when_cancelled() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let worktree = temp.path().join("repo");
        std::fs::create_dir_all(worktree.join(".git")).unwrap();
        let held = try_lock_git_mutations(&worktree).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        // One waiter polls the OS lock at the queue head, the other waits
        // behind it in the local FIFO: both wait paths must observe the flag.
        let (sender, receiver) = std::sync::mpsc::channel();
        let workers: Vec<_> = (0..2)
            .map(|_| {
                let (worktree, cancel, sender) = (worktree.clone(), cancel.clone(), sender.clone());
                std::thread::spawn(move || {
                    let result = try_lock_git_mutations_within_cancellable(
                        &worktree,
                        Duration::from_secs(60),
                        &cancel,
                    )
                    .map(|_| ())
                    .map_err(|error| error.kind());
                    sender.send(result).unwrap();
                })
            })
            .collect();

        std::thread::sleep(Duration::from_millis(100));
        assert!(
            receiver.try_recv().is_err(),
            "waiters keep waiting while the lock is held and not cancelled"
        );
        cancel.store(true, Ordering::Release);
        for _ in 0..2 {
            assert_eq!(
                receiver.recv_timeout(Duration::from_secs(5)).unwrap(),
                Err(std::io::ErrorKind::Interrupted),
                "cancellation must end the wait long before the 60 s budget"
            );
        }
        for worker in workers {
            worker.join().unwrap();
        }
        drop(held);
        assert!(
            try_lock_git_mutations_within(&worktree, Duration::from_millis(100)).is_ok(),
            "cancelled waiters must leave the queue and the lock usable"
        );
    }

    #[cfg(unix)]
    #[test]
    fn typed_git_lock_within_acquires_when_released_mid_wait() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let worktree = temp.path().join("repo");
        std::fs::create_dir_all(worktree.join(".git")).unwrap();
        let held = try_lock_git_mutations(&worktree).unwrap();
        let worker_worktree = worktree.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let acquired =
                try_lock_git_mutations_within(&worker_worktree, Duration::from_secs(5)).is_ok();
            sender.send(acquired).unwrap();
        });

        std::thread::sleep(Duration::from_millis(50));
        drop(held);
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(5)),
            Ok(true),
            "bounded acquisition must succeed when the lock is released in time"
        );
        worker.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn typed_git_lock_refuses_symlink_without_creating_its_target() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let worktree = temp.path().join("repo");
        std::fs::create_dir_all(worktree.join(".git")).unwrap();
        let outside = temp.path().join("outside");
        symlink(&outside, worktree.join(".git/thegn-git.lock")).unwrap();

        let error = try_lock_git_mutations(&worktree)
            .err()
            .expect("symlink lock path must be refused");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(
            !outside.exists(),
            "lock acquisition must not follow the link"
        );
        assert!(try_lock_git_mutations(&worktree).is_err());
        assert!(
            !outside.exists(),
            "lock acquisition must remain fail closed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn typed_git_lock_refuses_fifo_directory_and_missing_common_dir() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let worktree = temp.path().join("repo");
        std::fs::create_dir_all(worktree.join(".git")).unwrap();

        let fifo = worktree.join(".git/thegn-git.lock");
        nix::unistd::mkfifo(
            &fifo,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();
        assert_eq!(
            try_lock_git_mutations(&worktree)
                .err()
                .expect("FIFO lock path must be refused")
                .kind(),
            std::io::ErrorKind::InvalidInput,
            "FIFO must be rejected without blocking"
        );
        std::fs::remove_file(&fifo).unwrap();

        std::fs::create_dir(&fifo).unwrap();
        assert_eq!(
            try_lock_git_mutations(&worktree)
                .err()
                .expect("directory lock path must be refused")
                .kind(),
            std::io::ErrorKind::InvalidInput,
            "directory must be rejected"
        );
        std::fs::remove_dir(&fifo).unwrap();

        let no_git_worktree = temp.path().join("missing-git");
        std::fs::create_dir(&no_git_worktree).unwrap();
        assert_eq!(
            try_lock_git_mutations(&no_git_worktree)
                .err()
                .expect("lock creation must fail without a common directory")
                .kind(),
            std::io::ErrorKind::NotFound,
            "lock creation must report a missing common directory"
        );
    }

    #[test]
    fn slugify_basic() {
        assert_eq!(slugify("Fix Login!!"), "fix-login");
        assert_eq!(slugify("  a  b  "), "a-b");
        assert_eq!(slugify("tg/Brisk_Otter"), "tg-brisk-otter");
    }

    #[test]
    fn basename_last_component() {
        assert_eq!(basename("/home/x/repo"), "repo");
        assert_eq!(basename("repo"), "repo");
    }

    #[test]
    fn age_buckets() {
        let n = now();
        assert_eq!(age(n), "0s");
        assert_eq!(age(n - 120), "2m");
        assert_eq!(age(n - 7200), "2h");
    }

    #[test]
    fn age_secs_buckets_at_every_boundary() {
        assert_eq!(age_secs(0), "0s");
        assert_eq!(age_secs(59), "59s");
        assert_eq!(age_secs(60), "1m");
        assert_eq!(age_secs(3_599), "59m");
        assert_eq!(age_secs(3_600), "1h");
        assert_eq!(age_secs(86_399), "23h");
        assert_eq!(age_secs(86_400), "1d");
        assert_eq!(age_secs(172_800), "2d");
        assert_eq!(age_secs(86_400 * 400), "400d");
        assert_eq!(age_secs(-1), "0s");
        assert_eq!(age_secs(i64::MIN), "0s");
    }

    #[test]
    fn age_since_is_clock_free_and_saturating() {
        assert_eq!(age_since(1_000, 400), "10m");
        assert_eq!(age_since(100, 200), "0s");
        assert_eq!(age_since(i64::MIN, i64::MAX), "0s");
    }

    #[test]
    fn age_ago_secs_applies_the_just_now_floor() {
        assert_eq!(age_ago_secs(4, 5), "just now");
        assert_eq!(age_ago_secs(5, 5), "5s ago");
        assert_eq!(age_ago_secs(59, 60), "just now");
        assert_eq!(age_ago_secs(60, 60), "1m ago");
        assert_eq!(age_ago_secs(-3, 5), "just now");
        assert_eq!(age_ago_secs(86_400, 5), "1d ago");
        assert_eq!(age_ago_secs(0, 0), "0s ago");
    }

    #[test]
    fn age_ago_secs_matches_the_weather_and_disk_floors() {
        for diff in [0, 4, 5, 59, 60, 3_599, 3_600, 86_399, 86_400] {
            let weather = if diff < 60 {
                "just now".to_string()
            } else {
                format!("{} ago", age_secs(diff))
            };
            assert_eq!(age_ago_secs(diff, 60), weather);

            let disk = if diff < 5 {
                "just now".to_string()
            } else {
                format!("{} ago", age_secs(diff))
            };
            assert_eq!(age_ago_secs(diff, 5), disk);
        }
    }

    #[test]
    fn host_env_filter_keeps_infra_drops_secrets() {
        let input = vec![
            ("PATH".to_string(), "/usr/bin".to_string()),
            ("HOME".to_string(), "/home/x".to_string()),
            ("LC_ALL".to_string(), "C".to_string()),
            ("XDG_RUNTIME_DIR".to_string(), "/run/user/1000".to_string()),
            (
                "DBUS_SESSION_BUS_ADDRESS".to_string(),
                "unix:...".to_string(),
            ),
            ("NIX_PATH".to_string(), "nixpkgs=...".to_string()),
            ("THEGN_PROFILE".to_string(), "work".to_string()),
            // Secrets / launcher-shell leakage — must be dropped.
            ("GH_TOKEN".to_string(), "ghp_xxx".to_string()),
            ("GITHUB_TOKEN".to_string(), "ghp_yyy".to_string()),
            ("ANTHROPIC_API_KEY".to_string(), "sk-ant".to_string()),
            ("SSH_AUTH_SOCK".to_string(), "/tmp/agent".to_string()),
            ("MY_SECRET".to_string(), "hunter2".to_string()),
            ("AWS_SECRET_ACCESS_KEY".to_string(), "z".to_string()),
        ];
        let out = filter_host_env(input, &[]);
        let keys: std::collections::HashSet<&str> = out.iter().map(|(k, _)| k.as_str()).collect();
        for keep in [
            "PATH",
            "HOME",
            "LC_ALL",
            "XDG_RUNTIME_DIR",
            "DBUS_SESSION_BUS_ADDRESS",
            "NIX_PATH",
            "THEGN_PROFILE",
        ] {
            assert!(
                keys.contains(keep),
                "{keep} must survive the host-env filter"
            );
        }
        for drop in [
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "ANTHROPIC_API_KEY",
            "SSH_AUTH_SOCK",
            "MY_SECRET",
            "AWS_SECRET_ACCESS_KEY",
        ] {
            assert!(
                !keys.contains(drop),
                "{drop} must NOT leak past the host-env filter"
            );
        }
    }

    #[test]
    fn host_env_prefix_families_drop_credential_shaped_names() {
        let input = vec![
            ("THEGN_INBOX_SECRET".to_string(), "hmac-key".to_string()),
            ("THEGN_SIGNING_KEY".to_string(), "k".to_string()),
            ("THEGN_API_TOKEN".to_string(), "t".to_string()),
            ("THEGN_SANDBOX_AUTH".to_string(), "a".to_string()),
            (
                "NIX_ACCESS_TOKENS".to_string(),
                "github.com=ghp_x".to_string(),
            ),
            ("XDG_DB_PASSWORD".to_string(), "p".to_string()),
            // Instance routing is a deliberate pane contract and stays.
            ("THEGN_CONTROL_TOKEN".to_string(), "tgc_x".to_string()),
            ("THEGN_CONTROL_ADDR".to_string(), "127.0.0.1:1".to_string()),
            // Non-secret family members stay.
            ("THEGN_PROFILE".to_string(), "work".to_string()),
            ("XDG_RUNTIME_DIR".to_string(), "/run/user/1000".to_string()),
            (
                "THEGN_DATABASE_MIGRATION_AUTHORITY".to_string(),
                "x".to_string(),
            ),
        ];
        let kept = |out: Vec<(String, String)>| -> Vec<String> {
            out.into_iter().map(|(k, _)| k).collect()
        };
        let expected = vec![
            "THEGN_CONTROL_TOKEN".to_string(),
            "THEGN_CONTROL_ADDR".to_string(),
            "THEGN_PROFILE".to_string(),
            "XDG_RUNTIME_DIR".to_string(),
            "THEGN_DATABASE_MIGRATION_AUTHORITY".to_string(),
        ];
        assert_eq!(kept(filter_host_env(input.clone(), &[])), expected);
        let os_input = input
            .iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)));
        let os_kept: Vec<String> = filter_host_env_os(os_input, &[])
            .into_iter()
            .map(|(k, _)| k.into_string().unwrap())
            .collect();
        assert_eq!(os_kept, expected);
        // An explicit re-admit still wins for a name the operator chose.
        assert_eq!(
            kept(filter_host_env(input, &["THEGN_INBOX_SECRET".to_string()]))[0],
            "THEGN_INBOX_SECRET"
        );
    }

    #[test]
    fn host_env_filter_extra_readmits_named_var() {
        let input = vec![("SSH_AUTH_SOCK".to_string(), "/tmp/agent".to_string())];
        // Not admitted by default…
        assert!(filter_host_env(input.clone(), &[]).is_empty());
        // …but an explicit config re-admit lets it through.
        let out = filter_host_env(input, &["SSH_AUTH_SOCK".to_string()]);
        assert_eq!(
            out,
            vec![("SSH_AUTH_SOCK".to_string(), "/tmp/agent".to_string())]
        );
    }

    #[test]
    fn git_env_scrub_list_covers_dir_and_worktree() {
        // The two vars that actually retarget git at another tree must be in
        // the scrub set (the rest are belt-and-suspenders).
        assert!(GIT_ENV_VARS.contains(&"GIT_DIR"));
        assert!(GIT_ENV_VARS.contains(&"GIT_WORK_TREE"));
        assert!(GIT_ENV_VARS.contains(&"GIT_COMMON_DIR"));
    }

    #[test]
    fn git_cmd_marks_every_git_env_var_for_removal() {
        // Regression guard for the worktree/pre-commit-hook corruption class:
        // when the test suite (or any tool) is spawned by a git hook, git has
        // exported GIT_DIR/GIT_INDEX_FILE into the environment. `git_cmd` must
        // strip *every* GIT_ENV_VARS entry from the child so a `-C <dir>` call
        // operates on the intended repo, never the outer one. `env_remove`
        // surfaces in `get_envs()` as `(key, None)`; assert all are present.
        // (Thread-safe: inspects the Command's env overrides, never mutates the
        // process environment.)
        let cmd = git_cmd(std::path::Path::new("/tmp"));
        let removed: std::collections::HashSet<&std::ffi::OsStr> = cmd
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k)
            .collect();
        for var in GIT_ENV_VARS {
            assert!(
                removed.contains(std::ffi::OsStr::new(var)),
                "git_cmd must scrub {var} from the child environment"
            );
        }
    }

    #[test]
    fn git_cmd_disables_fsmonitor_before_the_subcommand() {
        // THE-225: `git_cmd` pins `core.fsmonitor=false` right after `-C <dir>`,
        // so no host-side invocation runs a fsmonitor program from repo config.
        let dir = std::path::Path::new("/tmp");
        let args: Vec<_> = git_cmd(dir)
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["-C", "/tmp", "-c", "core.fsmonitor=false"]);
    }

    #[cfg(unix)]
    #[test]
    fn git_program_resolves_the_first_executable_git_on_path() {
        use std::os::unix::fs::PermissionsExt as _;
        let scratch = tempfile::tempdir().unwrap();
        let plain = scratch.path().join("plain");
        let first = scratch.path().join("first");
        let second = scratch.path().join("second");
        for dir in [&plain, &first, &second] {
            std::fs::create_dir(dir).unwrap();
        }
        // Not executable: skipped, as exec would skip it.
        std::fs::write(plain.join("git"), "").unwrap();
        for dir in [&first, &second] {
            std::fs::write(dir.join("git"), "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(dir.join("git"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }
        let path = std::env::join_paths([&plain, &first, &second]).unwrap();
        assert_eq!(
            resolve_git_program(&path),
            first.join("git").into_os_string()
        );
        let relative_first = std::env::join_paths([Path::new("rel"), &first]).unwrap();
        assert_eq!(resolve_git_program(&relative_first), "git");
        let none = std::env::join_paths([&plain]).unwrap();
        assert_eq!(resolve_git_program(&none), "git");
        assert_eq!(resolve_git_program(std::ffi::OsStr::new("")), "git");
    }

    #[test]
    fn git_cmd_disables_optional_locks() {
        // Recurring read housekeeping (`git status`/`diff` hydration) must not
        // take `.git/index.lock`; `git_cmd` sets GIT_OPTIONAL_LOCKS=0 so the
        // optional stat-cache refresh is skipped. Required write locks are
        // unaffected. Inspects the Command's env overrides only — thread-safe.
        let cmd = git_cmd(std::path::Path::new("/tmp"));
        let set: std::collections::HashMap<&std::ffi::OsStr, &std::ffi::OsStr> = cmd
            .get_envs()
            .filter_map(|(k, v)| v.map(|v| (k, v)))
            .collect();
        assert_eq!(
            set.get(std::ffi::OsStr::new("GIT_OPTIONAL_LOCKS")).copied(),
            Some(std::ffi::OsStr::new("0")),
            "git_cmd must set GIT_OPTIONAL_LOCKS=0 so read housekeeping never locks the index"
        );
    }

    fn bounded_git_fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            git_cmd(dir.path())
                .args(["-c", "commit.gpgsign=false", "init", "-q"])
                .status()
                .unwrap()
                .success()
        );
        std::fs::create_dir_all(dir.path().join(".git/info")).unwrap();
        dir
    }

    #[test]
    fn bounded_git_output_shims_preserve_trim_and_empty_semantics() {
        let dir = bounded_git_fixture();
        assert_eq!(
            git_out(dir.path(), &["rev-parse", "--git-dir"]),
            Some(".git".into())
        );
        assert_eq!(git_out(dir.path(), &["status", "--porcelain"]), None);
        assert_eq!(
            git_out_allow_empty(dir.path(), &["status", "--porcelain"]),
            Some(String::new())
        );
        let plain = tempfile::tempdir().unwrap();
        assert_eq!(git_out(plain.path(), &["status", "--porcelain"]), None);
        assert_eq!(git_out_allow_empty(plain.path(), &["status"]), None);
    }

    #[test]
    fn path_bytes_from_output_strips_one_terminator_and_validates() {
        assert_eq!(path_bytes_from_output(b"/a\n").unwrap(), b"/a");
        assert_eq!(path_bytes_from_output(b"/a\r\n").unwrap(), b"/a");
        assert_eq!(path_bytes_from_output(b"/a ").unwrap(), b"/a ");
        assert_eq!(path_bytes_from_output(b"/a \n").unwrap(), b"/a ");
        assert!(matches!(
            path_bytes_from_output(b""),
            Err(GitPathError::Empty)
        ));
        assert!(matches!(
            path_bytes_from_output(b"\n"),
            Err(GitPathError::Empty)
        ));
        assert!(matches!(
            path_bytes_from_output(b"/a\n/b\n"),
            Err(GitPathError::Malformed)
        ));
        assert!(matches!(
            path_bytes_from_output(b"/a\0\n"),
            Err(GitPathError::Malformed)
        ));
    }

    #[test]
    fn git_path_error_displays_and_is_an_error() {
        use crate::git_run::GitOutcome;
        let err: Box<dyn std::error::Error> = Box::new(GitPathError::Empty);
        assert_eq!(err.to_string(), "git printed no path");
        assert_eq!(
            GitPathError::Malformed.to_string(),
            "git printed a malformed path"
        );
        assert!(
            GitPathError::UnsupportedRemotePath
                .to_string()
                .contains("not valid UTF-8")
        );
        assert!(
            !GitPathError::Git(GitOutcome::EmptyRefused)
                .to_string()
                .is_empty()
        );
    }

    fn init_repo_at(path: &Path) {
        std::fs::create_dir_all(path).unwrap();
        assert!(
            git_cmd(path)
                .args(["-c", "commit.gpgsign=false", "init", "-q"])
                .status()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn git_out_path_reads_toplevel_losslessly() {
        let dir = bounded_git_fixture();
        let canon = std::fs::canonicalize(dir.path()).unwrap();
        let top = git_out_path(dir.path(), &["rev-parse", "--show-toplevel"]).unwrap();
        assert_eq!(std::fs::canonicalize(top).unwrap(), canon);
        let common = git_out_path(
            dir.path(),
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .unwrap();
        assert_eq!(common, canon.join(".git"));

        let spaced = dir.path().join("repo ");
        init_repo_at(&spaced);
        let top = git_out_path(&spaced, &["rev-parse", "--show-toplevel"]).unwrap();
        assert_eq!(top, std::fs::canonicalize(&spaced).unwrap());
        assert!(top.to_string_lossy().ends_with("repo "));
        let common = git_out_path(
            &spaced,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .unwrap();
        assert_eq!(common, std::fs::canonicalize(&spaced).unwrap().join(".git"));

        if let Some(name) = path_from_git_bytes(b"bad\xffdir") {
            let odd = dir.path().join(name);
            if std::fs::create_dir_all(&odd).is_ok() {
                init_repo_at(&odd);
                let top = git_out_path(&odd, &["rev-parse", "--show-toplevel"]).unwrap();
                assert_eq!(top, std::fs::canonicalize(&odd).unwrap());
                let common = git_out_path(
                    &odd,
                    &["rev-parse", "--path-format=absolute", "--git-common-dir"],
                )
                .unwrap();
                assert_eq!(common, std::fs::canonicalize(&odd).unwrap().join(".git"));
            }
        }
    }

    #[test]
    fn git_out_path_reports_failure_and_empty_output() {
        let plain = tempfile::tempdir().unwrap();
        assert!(matches!(
            git_out_path(plain.path(), &["rev-parse", "--show-toplevel"]),
            Err(GitPathError::Git(_))
        ));
        let dir = bounded_git_fixture();
        assert!(matches!(
            git_out_path(dir.path(), &["status", "--porcelain"]),
            Err(GitPathError::Empty)
        ));
    }

    #[test]
    fn git_out_result_returns_trimmed_text_and_empty() {
        let dir = bounded_git_fixture();
        assert!(
            git_cmd(dir.path())
                .args(["-c", "commit.gpgsign=false", "-c", "user.name=t"])
                .args(["-c", "user.email=t@example.invalid"])
                .args(["commit", "-q", "--allow-empty", "-m", "init"])
                .status()
                .unwrap()
                .success()
        );
        let head = git_out_result(dir.path(), &["rev-parse", "HEAD"]).unwrap();
        assert_eq!(head.len(), 40, "{head:?}");
        assert!(head.chars().all(|c| c.is_ascii_hexdigit()), "{head:?}");
        assert_eq!(
            git_out_result(dir.path(), &["diff", "--name-only"]).unwrap(),
            ""
        );
    }

    #[test]
    fn git_out_result_types_a_missing_ref_as_exit_1() {
        use crate::git_run::GitOutcome;
        let dir = bounded_git_fixture();
        let read = git_out_result(
            dir.path(),
            &["rev-parse", "--verify", "--quiet", "refs/heads/nope"],
        );
        assert!(
            matches!(read, Err(GitOutcome::Exit { code: Some(1), .. })),
            "{read:?}"
        );
    }

    #[test]
    fn git_out_result_types_a_missing_dir_as_failure() {
        let parent = tempfile::tempdir().unwrap();
        let missing = parent.path().join("does-not-exist");
        let err = git_out_result(&missing, &["rev-parse", "HEAD"]).unwrap_err();
        assert!(!err.is_success(), "{err:?}");
    }

    #[test]
    fn git_text_error_is_a_std_error() {
        use crate::git_run::{GitOutcome, GitTextError};
        fn takes(_: &dyn std::error::Error) {}
        takes(&GitTextError::InvalidUtf8);
        takes(&GitOutcome::Timeout);
        assert_eq!(
            anyhow::Error::from(GitTextError::InvalidUtf8).to_string(),
            GitTextError::InvalidUtf8.to_string()
        );
        assert_eq!(
            anyhow::Error::from(GitOutcome::Timeout).to_string(),
            GitOutcome::Timeout.to_string()
        );
    }

    #[test]
    fn git_out_raw_and_strict_are_byte_exact() {
        use crate::git_run::{GitOutcome, GitTextError};
        let dir = bounded_git_fixture();
        assert_eq!(
            git_out_raw(dir.path(), &["status", "--porcelain"]).unwrap(),
            Vec::<u8>::new()
        );
        let plain = tempfile::tempdir().unwrap();
        assert!(matches!(
            git_out_raw(plain.path(), &["status", "--porcelain"]),
            Err(GitOutcome::Exit { .. })
        ));
        assert!(matches!(
            git_out_strict(plain.path(), &["status", "--porcelain"]),
            Err(GitTextError::Failed(GitOutcome::Exit { .. }))
        ));
        let run = |args: &[&str]| {
            assert!(
                git_cmd(dir.path())
                    .args(["-c", "commit.gpgsign=false", "-c", "user.name=t"])
                    .args(["-c", "user.email=t@example.invalid"])
                    .args(args)
                    .status()
                    .unwrap()
                    .success(),
                "git {args:?}"
            );
        };
        run(&["commit", "-q", "--allow-empty", "-m", "init"]);
        let head = git_out_strict(dir.path(), &["rev-parse", "HEAD"]).unwrap();
        assert!(head.ends_with('\n'), "strict output must stay untrimmed");
        // git re-encodes a non-UTF-8 commit message to UTF-8, so store the byte in a blob
        // (kept verbatim) and read it back with cat-file.
        let blob = dir.path().join("blob.bin");
        std::fs::write(&blob, b"bad \xff byte\n").unwrap();
        let sha =
            git_out_strict(dir.path(), &["hash-object", "-w", blob.to_str().unwrap()]).unwrap();
        let sha = sha.trim();
        assert!(matches!(
            git_out_strict(dir.path(), &["cat-file", "blob", sha]),
            Err(GitTextError::InvalidUtf8)
        ));
        assert_eq!(
            git_out_raw(dir.path(), &["cat-file", "blob", sha]).unwrap(),
            b"bad \xff byte\n".to_vec()
        );
    }

    #[test]
    fn worktree_entries_keeps_a_trailing_space_in_a_linked_path() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let linked = temp.path().join("wt trailing ");
        let run = |args: &[&str]| {
            git_cmd(&root)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap()
        };
        assert!(run(&["init", "-q", "-b", "main"]).status.success());
        assert!(
            run(&["commit", "-q", "--allow-empty", "-m", "init"])
                .status
                .success()
        );
        let linked_arg = linked.to_string_lossy().into_owned();
        if !run(&["worktree", "add", "-q", "-b", "feat", &linked_arg])
            .status
            .success()
        {
            return;
        }
        let canonical = std::fs::canonicalize(&linked).unwrap();
        let entries = worktree_entries(&root).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(
            entries
                .iter()
                .any(|e| e.path == canonical.to_string_lossy()
                    && e.branch.as_deref() == Some("feat")),
            "{entries:?}"
        );
    }

    #[test]
    fn bounded_git_ok_and_spawn_count_keep_their_contracts() {
        let dir = bounded_git_fixture();
        assert!(git_ok(dir.path(), &["status", "--porcelain"]));
        assert!(!git_ok(
            dir.path(),
            &["rev-parse", "--verify", "no-such-object"]
        ));
        let before = core_git_spawn_count();
        assert_eq!(
            git_out_allow_empty(dir.path(), &["status", "--porcelain"]),
            Some(String::new())
        );
        assert!(
            core_git_spawn_count() > before,
            "git_out_allow_empty must count its spawn"
        );
    }

    #[test]
    fn bounded_git_policy_rejects_timeout_and_output_limit() {
        let dir = bounded_git_fixture();
        let timeout = crate::git_run::GitPolicy {
            deadline: Duration::from_millis(100),
            ..crate::git_run::GitPolicy::read(Duration::from_millis(100))
        };
        let started = Instant::now();
        assert_eq!(
            git_out_allow_empty_with_policy(
                dir.path(),
                &["-c", "alias.hang=!sleep 30", "hang"],
                &timeout,
            ),
            None
        );
        assert!(started.elapsed() < Duration::from_secs(10));

        let tiny = crate::git_run::GitPolicy {
            stdout_cap: 1,
            ..crate::git_run::GitPolicy::read(Duration::from_secs(1))
        };
        assert_eq!(
            git_out_allow_empty_with_policy(dir.path(), &["rev-parse", "--git-dir"], &tiny),
            None
        );
    }

    #[test]
    fn bounded_git_outcome_classes_are_typed() {
        use crate::git_run::GitOutcome;
        assert_eq!(git_outcome_class(&GitOutcome::Timeout), "timeout");
        assert_eq!(
            git_outcome_class(&GitOutcome::OutputLimit(thegn_proc::Which::Stdout)),
            "output_limit"
        );
        assert_eq!(git_outcome_class(&GitOutcome::Cancelled), "cancelled");
        assert_eq!(
            git_outcome_class(&GitOutcome::EmptyRefused),
            "empty_refused"
        );
        assert_eq!(
            git_outcome_class(&GitOutcome::Exit {
                code: Some(2),
                stderr_tail: String::new()
            }),
            "exit"
        );
        assert_eq!(
            git_outcome_class(&GitOutcome::Spawn(std::io::Error::other("spawn"))),
            "spawn"
        );
        assert_eq!(
            git_outcome_class(&GitOutcome::Supervise(String::new())),
            "supervise"
        );
        assert_eq!(git_outcome_class(&GitOutcome::Ok(Vec::new())), "ok");
        assert_eq!(git_outcome_class(&GitOutcome::EmptyOk), "empty_ok");
    }

    #[test]
    fn heal_strips_stray_core_worktree_even_with_a_missing_target() {
        // Build a real main checkout, then inject the pollution by TEXT — a
        // missing target path, the worst case where `git config` itself aborts.
        let dir = std::env::temp_dir().join(format!("tg-heal-strip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test setup: fresh scratch dir
        std::fs::create_dir_all(&dir).unwrap();
        assert!(
            git_cmd(&dir)
                .args(["init", "-q", "-b", "main"])
                .status()
                .unwrap()
                .success()
        );
        let cfg = dir.join(".git/config");
        let mut text = std::fs::read_to_string(&cfg).unwrap();
        text.push_str("\tworktree = /no/such/tree\n"); // append under [core]
        std::fs::write(&cfg, &text).unwrap();

        assert!(
            heal_main_checkout_worktree(&dir),
            "heal should report a fix"
        );
        assert!(
            !std::fs::read_to_string(&cfg)
                .unwrap()
                .contains("worktree ="),
            "core.worktree line is gone after heal"
        );
        // Idempotent: a clean repo is a no-op.
        assert!(!heal_main_checkout_worktree(&dir));

        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn heal_leaves_linked_worktrees_untouched() {
        // A linked worktree's `.git` is a FILE, and its config legitimately
        // sets core.worktree — heal must never touch those.
        let dir = std::env::temp_dir().join(format!("tg-heal-linked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test setup: fresh scratch dir
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".git"), "gitdir: /elsewhere/.git/worktrees/wt\n").unwrap();

        assert!(
            !heal_main_checkout_worktree(&dir),
            "a .git FILE (linked worktree) is never healed"
        );

        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    /// Build a real repo whose `main` ref has been advanced c0→c1 by plumbing
    /// (`update-ref`) WITHOUT touching the working tree — the exact drift a fold
    /// leaves behind. Returns `(dir, c0, c1)`; the tree is still at `c0`.
    fn drifted_repo(tag: &str) -> (PathBuf, String, String) {
        let dir = std::env::temp_dir().join(format!("tg-resync-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test setup: fresh scratch dir
        std::fs::create_dir_all(&dir).unwrap();
        let g = |args: &[&str]| {
            assert!(
                git_cmd(&dir).args(args).output().unwrap().status.success(),
                "git {} failed",
                args.join(" ")
            );
        };
        g(&["init", "-q", "-b", "main"]);
        g(&["config", "user.name", "t"]);
        g(&["config", "user.email", "t@e"]);
        g(&["config", "commit.gpgsign", "false"]);
        std::fs::write(dir.join("base.txt"), "base\n").unwrap();
        g(&["add", "base.txt"]);
        g(&["commit", "-qm", "c0"]);
        let c0 = git_out(&dir, &["rev-parse", "HEAD"]).unwrap();
        // Build c1 (adds a.txt) on a side branch so `main`'s working tree stays
        // at c0, then fast-forward the ref by plumbing — no checkout.
        g(&["checkout", "-q", "-b", "feat"]);
        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        g(&["add", "a.txt"]);
        g(&["commit", "-qm", "c1"]);
        let c1 = git_out(&dir, &["rev-parse", "HEAD"]).unwrap();
        g(&["checkout", "-q", "main"]);
        // best-effort: test cleanup: scratch removal must never fail the test
        std::fs::remove_file(dir.join("a.txt")).ok(); // main's tree is c0 again
        g(&["update-ref", "refs/heads/main", &c1, &c0]);
        (dir, c0, c1)
    }

    #[test]
    fn parse_worktree_branches_pairs_paths_with_their_branch() {
        // Deliberately use Git's NUL-framed `-z` form, including empty record
        // separators; `branch` is absent on a detached or bare entry.
        let porc = "worktree /repo\0HEAD aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\0branch refs/heads/main\0\0worktree /wt/feature\0HEAD bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\0branch refs/heads/ba/rearch\0\0worktree /wt/detached\0HEAD cccccccccccccccccccccccccccccccccccccccc\0detached\0\0worktree /repo/bare\0bare\0\0";
        let pairs = parse_worktree_branches(porc).unwrap();
        assert_eq!(
            pairs,
            vec![
                ("/repo".to_string(), Some("main".to_string())),
                ("/wt/feature".to_string(), Some("ba/rearch".to_string())),
                ("/wt/detached".to_string(), None),
                ("/repo/bare".to_string(), None),
            ]
        );
        assert!(parse_worktree_branches("").unwrap().is_empty());
        // THE-376: the -z grammar is strict, so a field this parser does not
        // know is malformed input (fail closed) rather than silently skipped.
        assert_eq!(
            parse_worktree_branches(
                "worktree /a\0HEAD eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee\0branch refs/heads/x\0future-field v\0\0"
            ),
            None
        );
    }

    #[test]
    fn checkouts_of_branch_finds_linked_worktrees_not_just_the_main_one() {
        let pairs = parse_worktree_branches(
            "worktree /repo\0HEAD aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\0branch refs/heads/main\0\0worktree /wt/x\0HEAD bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\0branch refs/heads/ba/rearch\0\0",
        )
        .unwrap();
        // The regression this exists for: the target branch is checked out in a
        // LINKED worktree while the main checkout sits on another branch.
        assert_eq!(checkouts_of_branch(&pairs, "ba/rearch"), vec!["/wt/x"]);
        assert_eq!(checkouts_of_branch(&pairs, "main"), vec!["/repo"]);
        assert!(checkouts_of_branch(&pairs, "nope").is_empty());
        // A branch-shaped prefix must not match by accident.
        assert!(checkouts_of_branch(&pairs, "ba").is_empty());
    }

    #[test]
    fn parse_worktree_branches_keeps_exact_paths() {
        let pairs = parse_worktree_branches(
            "worktree /wt/a\nb \0HEAD dddddddddddddddddddddddddddddddddddddddd\0branch refs/heads/feat\0\0",
        )
        .unwrap();
        assert_eq!(
            pairs,
            vec![("/wt/a\nb ".to_string(), Some("feat".to_string()))]
        );
    }

    #[test]
    fn parse_worktree_branches_rejects_malformed_framing() {
        for malformed in [
            "worktree /repo\0HEAD deadbeef\0branch refs/heads/main\0",
            "worktree /repo\0branch refs/heads/main\0\0",
            "branch refs/heads/main\0\0",
            "worktree /repo\0HEAD deadbeef\0branch refs/heads/main\0branch refs/heads/other\0\0",
            "worktree \0\0",
        ] {
            assert!(
                parse_worktree_branches(malformed).is_none(),
                "accepted malformed listing {malformed:?}"
            );
        }
    }

    #[test]
    fn parse_worktree_entries_retains_discovery_exclusions() {
        let oid = "a".repeat(40);
        let porcelain = format!(
            "worktree /wt/locked\0HEAD {oid}\0branch refs/heads/locked\0locked reason\0\0\
             worktree /wt/prunable\0HEAD {oid}\0branch refs/heads/prunable\0prunable missing\0\0\
             worktree /wt/detached\0HEAD {oid}\0detached\0\0worktree /repo/bare\0bare\0\0"
        );
        let entries = parse_worktree_entries(&porcelain).unwrap();
        assert!(entries[0].locked);
        assert!(entries[1].prunable);
        assert!(entries[2].detached && entries[2].branch.is_none());
        assert!(entries[3].bare);
    }

    #[test]
    fn parse_worktree_entries_rejects_incomplete_duplicate_and_oversized_records() {
        let oid = "a".repeat(40);
        for malformed in [
            "worktree /incomplete\0\0".to_string(),
            format!("worktree /r\0HEAD {oid}\0bare\0\0"),
            "worktree /r\0bare\0bare\0\0".to_string(),
            "worktree /r\0bare\0unknown field\0\0".to_string(),
            format!("worktree /r\0HEAD {oid}\0locked\0locked again\0\0"),
            format!("worktree /r\0HEAD {oid}\0branch refs/heads/\0\0"),
            "worktree /r\0bare\0\0worktree /r\0bare\0\0".to_string(),
        ] {
            assert!(
                parse_worktree_entries(&malformed).is_none(),
                "{malformed:?}"
            );
        }

        let long_path = format!("worktree {}\0bare\0\0", "x".repeat(32 * 1024 + 1));
        assert!(parse_worktree_entries(&long_path).is_none());
        let too_many: String = (0..10_001)
            .map(|index| format!("worktree /w{index}\0bare\0\0"))
            .collect();
        assert!(parse_worktree_entries(&too_many).is_none());
    }

    #[test]
    fn worktree_branches_reads_a_linked_worktree_with_a_newline_in_its_path() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let linked = temp.path().join("wt\nnl");
        let run = |args: &[&str]| {
            git_cmd(&root)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args(args)
                .output()
                .unwrap()
        };
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.name", "test"],
            &["config", "user.email", "test@example.invalid"],
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        ] {
            assert!(run(args).status.success(), "git {args:?}");
        }
        let linked_arg = linked.to_string_lossy().into_owned();
        let added = run(&["worktree", "add", "-q", "-b", "feat", &linked_arg]);
        if !added.status.success() {
            return;
        }

        let canonical = std::fs::canonicalize(&linked).unwrap();
        let expected = (
            canonical.to_string_lossy().into_owned(),
            Some("feat".to_string()),
        );
        let branches = worktree_branches(&root).unwrap();
        assert!(branches.contains(&expected), "listing: {branches:?}");
    }

    #[test]
    fn manual_fix_quotes_a_path_with_shell_specials() {
        let r = CheckoutResync {
            path: PathBuf::from("/wt/my repo;rm -rf x"),
            outcome: ResyncOutcome::Skipped("uncommitted changes overlap the landed files"),
            old: "aaa".into(),
            new: "bbb".into(),
        };
        assert_eq!(
            r.manual_fix(),
            "git -C '/wt/my repo;rm -rf x' read-tree -m -u aaa bbb"
        );
    }

    #[test]
    fn manual_fix_renders_each_shell_dialect() {
        let r = CheckoutResync {
            path: PathBuf::from("C:/src/repo[1]/it's here"),
            outcome: ResyncOutcome::Skipped("uncommitted changes overlap the landed files"),
            old: "aaa".into(),
            new: "bbb".into(),
        };
        assert_eq!(
            r.manual_fix_for(RecoveryShell::Posix),
            "git -C 'C:/src/repo[1]/it'\\''s here' read-tree -m -u aaa bbb"
        );
        assert_eq!(
            r.manual_fix_for(RecoveryShell::PowerShell),
            "git -C 'C:/src/repo[1]/it''s here' read-tree -m -u 'aaa' 'bbb'"
        );
        assert_eq!(
            r.manual_fix_for(RecoveryShell::Cmd),
            "git -C \"C:/src/repo[1]/it's here\" read-tree -m -u aaa bbb"
        );
        let cmd_path = RecoveryShell::Cmd.quote("C:/src/repo[1]");
        assert_eq!(cmd_path, "C:/src/repo[1]");
    }

    #[test]
    fn empty_or_relative_base_dir_vars_fall_back_to_defaults() {
        for os in [HostOs::Linux, HostOs::MacOs, HostOs::Other] {
            let empty = |key: &str| match key {
                "HOME" => Some(OsString::from("/home/test")),
                "XDG_CONFIG_HOME" | "XDG_STATE_HOME" => Some(OsString::new()),
                _ => None,
            };
            assert_eq!(
                xdg_config_home_for(os, &empty),
                PathBuf::from("/home/test/.config")
            );
            assert_eq!(
                xdg_state_home_for(os, &empty),
                PathBuf::from("/home/test/.local/state")
            );
            assert_eq!(
                thegn_config_dir_for(os, &empty),
                PathBuf::from("/home/test/.config/thegn")
            );

            let relative = |key: &str| match key {
                "HOME" => Some(OsString::from("/home/test")),
                "XDG_CONFIG_HOME" => Some(OsString::from("cfg")),
                "XDG_STATE_HOME" => Some(OsString::from("state")),
                _ => None,
            };
            assert_eq!(
                xdg_config_home_for(os, &relative),
                PathBuf::from("/home/test/.config")
            );
            assert_eq!(
                xdg_state_home_for(os, &relative),
                PathBuf::from("/home/test/.local/state")
            );

            let empty_home = |key: &str| (key == "HOME").then(OsString::new);
            assert_eq!(home_for(os, &empty_home), PathBuf::from("/"));
            assert!(xdg_state_home_for(os, &empty_home).has_root());
        }
        let empty_windows = |key: &str| {
            matches!(key, "USERPROFILE" | "APPDATA" | "LOCALAPPDATA").then(OsString::new)
        };
        assert_eq!(
            home_for(HostOs::Windows, &empty_windows),
            PathBuf::from("C:\\")
        );
        assert_eq!(
            xdg_config_home_for(HostOs::Windows, &empty_windows),
            PathBuf::from("C:\\").join("AppData").join("Roaming")
        );
        assert_eq!(
            xdg_state_home_for(HostOs::Windows, &empty_windows),
            PathBuf::from("C:\\").join("AppData").join("Local")
        );
    }

    #[test]
    #[cfg(not(windows))]
    fn empty_shell_var_falls_back_to_bin_sh() {
        assert_eq!(shell_from(Some(String::new())), "/bin/sh");
        assert_eq!(shell_from(Some("  ".into())), "/bin/sh");
        assert_eq!(shell_from(None), "/bin/sh");
        assert_eq!(shell_from(Some("/bin/zsh".into())), "/bin/zsh");
    }

    #[test]
    fn sh_quote_quotes_a_leading_equals_sign() {
        // zsh expands an unquoted `=word` to the path of command `word`.
        assert_eq!(sh_quote("=foo"), "'=foo'");
        assert_eq!(sh_quote("KEY=val"), "KEY=val");
        assert_eq!(sh_quote("--opt=1"), "--opt=1");
    }

    #[test]
    #[cfg(unix)]
    fn which_path_skips_a_non_executable_file_earlier_on_path() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let shadow = first.join("thegn-probe-tool");
        let real = second.join("thegn-probe-tool");
        std::fs::write(&shadow, "data").unwrap();
        std::fs::set_permissions(&shadow, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(&real, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths([&first, &second]).unwrap();
        assert_eq!(
            which_path_in("thegn-probe-tool", &path),
            Some(real.to_string_lossy().into_owned())
        );
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(which_path_in("thegn-probe-tool", &path), None);
    }

    #[test]
    #[cfg(unix)]
    fn which_lookup_through_absolute_path_survives_a_missing_cwd() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let tool = temp.path().join("thegn-cwdless-tool");
        std::fs::write(&tool, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths([temp.path()]).unwrap();
        let names = [OsString::from("thegn-cwdless-tool")];
        // A deleted working directory makes `current_dir()` fail; an absolute
        // PATH entry must still resolve without it.
        assert_eq!(
            which_in_by_from(&path, &names, is_executable_file, || None),
            Some(tool)
        );
    }

    #[test]
    #[cfg(unix)]
    fn which_lookup_anchors_a_relative_hit_at_the_cwd_only_when_known() {
        let rel = std::ffi::OsStr::new("relative-bin");
        let names = [OsString::from("thegn-relative-tool")];
        let usable = |p: &Path| p == Path::new("relative-bin/thegn-relative-tool");
        assert_eq!(
            which_in_by_from(rel, &names, usable, || Some(PathBuf::from("/anchor"))),
            Some(PathBuf::from("/anchor/relative-bin/thegn-relative-tool"))
        );
        assert_eq!(which_in_by_from(rel, &names, usable, || None), None);
    }

    #[test]
    #[cfg(unix)]
    fn which_path_checks_execute_access_for_the_effective_user() {
        use std::os::unix::fs::PermissionsExt;
        if nix::unistd::geteuid().as_raw() == 0 {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let shadow = first.join("thegn-effective-access-tool");
        let real = second.join("thegn-effective-access-tool");
        std::fs::write(&shadow, "data").unwrap();
        std::fs::set_permissions(&shadow, std::fs::Permissions::from_mode(0o645)).unwrap();
        std::fs::write(&real, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths([&first, &second]).unwrap();
        assert_eq!(
            which_path_in("thegn-effective-access-tool", &path),
            Some(real.to_string_lossy().into_owned())
        );
    }

    #[test]
    fn manual_fix_is_the_two_way_merge_not_a_reset() {
        let r = CheckoutResync {
            path: PathBuf::from("/wt/x"),
            outcome: ResyncOutcome::Skipped("checkout has uncommitted changes"),
            old: "aaa".into(),
            new: "bbb".into(),
        };
        let cmd = r.manual_fix();
        assert_eq!(cmd, "git -C /wt/x read-tree -m -u aaa bbb");
        // `reset --hard` would destroy the uncommitted work that caused the
        // skip; `reset --keep <branch>` is a working-tree no-op here, because
        // HEAD already resolves to `new` — it unstages but leaves the landed
        // files missing from disk. Neither is a valid suggestion.
        assert!(!cmd.contains("--hard"));
        assert!(!cmd.contains("reset"));
    }

    #[test]
    fn resync_ff_checkout_heals_clean_drift_and_guards_the_rest() {
        let (dir, c0, c1) = drifted_repo("guards");
        // No movement → skip.
        assert_eq!(
            resync_ff_checkout(&dir, "main", &c1, &c1),
            ResyncOutcome::Skipped("unchanged")
        );
        // Not a fast-forward (old/new reversed) → skip.
        assert_eq!(
            resync_ff_checkout(&dir, "main", &c1, &c0),
            ResyncOutcome::Skipped("not a fast-forward")
        );
        // Wrong branch name → skip.
        assert_eq!(
            resync_ff_checkout(&dir, "other", &c0, &c1),
            ResyncOutcome::Skipped("checkout on a different branch")
        );
        // The real fast-forward → healed; the folded file lands on disk.
        assert_eq!(
            resync_ff_checkout(&dir, "main", &c0, &c1),
            ResyncOutcome::Healed
        );
        assert!(dir.join("a.txt").exists());
        assert_eq!(git_out(&dir, &["status", "--porcelain"]), None);
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn resync_ff_checkout_skips_a_dirty_or_detached_checkout() {
        let (dir, c0, c1) = drifted_repo("dirty");
        // Genuine uncommitted work in the checkout → skip (never clobbered).
        std::fs::write(dir.join("base.txt"), "MY EDIT\n").unwrap();
        assert_eq!(
            resync_ff_checkout(&dir, "main", &c0, &c1),
            ResyncOutcome::Skipped("checkout has uncommitted changes")
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("base.txt")).unwrap(),
            "MY EDIT\n"
        );
        // Detached HEAD → skip.
        std::fs::write(dir.join("base.txt"), "base\n").unwrap();
        assert!(
            git_cmd(&dir)
                .args(["checkout", "-q", "--detach"])
                .output()
                .unwrap()
                .status
                .success()
        );
        assert_eq!(
            resync_ff_checkout(&dir, "main", &c0, &c1),
            ResyncOutcome::Skipped("detached HEAD")
        );
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn resync_ff_checkout_aborts_rather_than_clobber_an_untracked_collision() {
        let (dir, c0, c1) = drifted_repo("collision");
        // An UNTRACKED file at a path the fast-forward wants to create. It's
        // invisible to `diff-index` (so the guards pass) but `read-tree -m -u`
        // refuses to overwrite it → Failed, and the file is left intact.
        std::fs::write(dir.join("a.txt"), "MINE\n").unwrap();
        assert_eq!(
            resync_ff_checkout(&dir, "main", &c0, &c1),
            ResyncOutcome::Failed
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "MINE\n"
        );
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    /// Plant a `post-index-change` hook that records each run in `.git/hook-ran`.
    #[cfg(unix)]
    fn plant_index_hook(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let marker = dir.join(".git").join("hook-ran");
        let hook = dir.join(".git").join("hooks").join("post-index-change");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(
            &hook,
            format!("#!/bin/sh\necho ran >> '{}'\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        marker
    }

    #[cfg(unix)]
    #[test]
    fn resync_ff_checkout_never_runs_repository_hooks() {
        let (dir, c0, c1) = drifted_repo("hookfence");
        let marker = plant_index_hook(&dir);
        assert_eq!(
            resync_ff_checkout(&dir, "main", &c0, &c1),
            ResyncOutcome::Healed
        );
        assert!(dir.join("a.txt").exists());
        assert!(
            !marker.exists(),
            "host-automatic read-tree must not run the post-index-change hook"
        );
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[cfg(unix)]
    #[test]
    fn resync_branch_checkouts_dirty_retry_never_runs_repository_hooks() {
        let (dir, c0, c1) = drifted_repo("hookfence-dirty");
        let marker = plant_index_hook(&dir);
        // An unrelated edit makes the guarded path skip, so the retry's own
        // `read-tree -m -u` is the one that heals.
        std::fs::write(dir.join("base.txt"), "MY EDIT\n").unwrap();
        let results = resync_branch_checkouts(&dir, "main", &c0, &c1);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].outcome, ResyncOutcome::Healed);
        assert!(dir.join("a.txt").exists());
        assert!(
            !marker.exists(),
            "host-automatic read-tree must not run the post-index-change hook"
        );
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn heal_fast_forwards_a_stale_main_checkout() {
        let (dir, _c0, _c1) = drifted_repo("startup");
        // The startup/switch healer discovers the stale tree (dirty vs HEAD but
        // clean vs an ancestor) and fast-forwards it with no `old` tip handed in.
        assert!(
            heal_main_checkout_worktree(&dir),
            "stale checkout should heal"
        );
        assert!(dir.join("a.txt").exists());
        assert_eq!(git_out(&dir, &["status", "--porcelain"]), None);
        // Idempotent once coherent.
        assert!(!heal_main_checkout_worktree(&dir));
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    fn refused_config_repair_does_not_skip_the_resync() {
        let (dir, _c0, _c1) = drifted_repo("refused");
        // A valid, harmless core.worktree (the checkout itself) plus a held
        // config.lock makes the repair refuse.
        let g = |args: &[&str]| {
            assert!(git_cmd(&dir).args(args).output().unwrap().status.success());
        };
        g(&["config", "core.worktree", dir.to_str().unwrap()]);
        std::fs::write(dir.join(".git/config.lock"), "held").unwrap();
        assert!(
            heal_main_checkout_worktree(&dir),
            "resync still runs after a refused repair"
        );
        assert!(dir.join("a.txt").exists());
        let _ = std::fs::remove_dir_all(&dir); // best-effort: test cleanup: scratch removal must never fail the test
    }

    #[test]
    #[cfg(windows)]
    fn test_windows_shell_resolution() {
        let shell = shell();
        assert!(
            shell.ends_with("pwsh.exe")
                || shell.ends_with("powershell.exe")
                || shell.ends_with("cmd.exe")
        );
    }

    fn mutation_txn_test_worktree() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let worktree = temp.path().join("repo");
        std::fs::create_dir_all(worktree.join(".git")).unwrap();
        (temp, worktree)
    }

    #[test]
    fn mutation_txn_grants_nested_locks_on_its_own_thread() {
        let (_temp, worktree) = mutation_txn_test_worktree();
        let txn = begin_git_mutation(&worktree, Duration::from_secs(1)).unwrap();
        let nested_lock = try_lock_git_mutations_within(&worktree, Duration::from_millis(100));
        assert!(
            nested_lock.is_ok(),
            "a transaction holder gets a reentrant lock grant"
        );
        let inner = begin_git_mutation(&worktree, Duration::from_millis(100));
        assert!(inner.is_ok(), "a nested transaction reuses the outer lock");
        drop(inner);
        drop(nested_lock);
        assert_eq!(txn.key(), git_lock_key(&worktree).unwrap());
        let still_held = try_lock_git_mutations_within(&worktree, Duration::from_millis(100));
        assert!(
            still_held.is_ok(),
            "nested guard drops must leave the outer txn registered"
        );
        drop(still_held);
        drop(txn);
    }

    #[test]
    fn mutation_txn_still_excludes_other_threads() {
        let (_temp, worktree) = mutation_txn_test_worktree();
        let txn = begin_git_mutation(&worktree, Duration::from_secs(1)).unwrap();
        let contender = worktree.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = try_lock_git_mutations_within(&contender, Duration::from_millis(100))
                .map(|_| ())
                .map_err(|error| error.kind());
            sender.send(result).unwrap();
        });
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(2)).unwrap(),
            Err(std::io::ErrorKind::TimedOut),
            "another thread must not inherit the transaction's reentrant grant"
        );
        worker.join().unwrap();
        drop(txn);

        let contender = worktree.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let acquired =
                try_lock_git_mutations_within(&contender, Duration::from_secs(1)).is_ok();
            sender.send(acquired).unwrap();
        });
        assert_eq!(receiver.recv_timeout(Duration::from_secs(2)), Ok(true));
        worker.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn mutation_txn_key_is_canonical_across_symlinked_paths() {
        use std::os::unix::fs::symlink;

        let (temp, worktree) = mutation_txn_test_worktree();
        let alias = temp.path().join("alias");
        symlink(&worktree, &alias).unwrap();
        let txn = begin_git_mutation(&worktree, Duration::from_secs(1)).unwrap();
        let lock = try_lock_git_mutations_within(&alias, Duration::from_millis(100));
        assert!(
            lock.is_ok(),
            "the symlink alias shares the canonical transaction key"
        );
        drop(lock);
        drop(txn);
    }

    #[test]
    fn plain_git_lock_is_not_reentrant() {
        let (_temp, worktree) = mutation_txn_test_worktree();
        let held = try_lock_git_mutations(&worktree).unwrap();
        let nested = try_lock_git_mutations_within(&worktree, Duration::from_millis(100));
        assert!(matches!(nested, Err(ref error) if error.kind() == std::io::ErrorKind::TimedOut));
        drop(held);
    }

    #[test]
    fn mutation_txn_releases_after_outermost_drop() {
        let (_temp, worktree) = mutation_txn_test_worktree();
        let outer = begin_git_mutation(&worktree, Duration::from_secs(1)).unwrap();
        let inner = begin_git_mutation(&worktree, Duration::from_millis(100)).unwrap();
        drop(inner);
        let contender = worktree.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = try_lock_git_mutations_within(&contender, Duration::from_millis(100))
                .map(|_| ())
                .map_err(|error| error.kind());
            sender.send(result).unwrap();
        });
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(2)).unwrap(),
            Err(std::io::ErrorKind::TimedOut),
            "dropping an inner txn must leave the outer lock held"
        );
        worker.join().unwrap();
        drop(outer);
        assert!(try_lock_git_mutations_within(&worktree, Duration::from_millis(100)).is_ok());
    }

    #[test]
    #[cfg(windows)]
    fn test_windows_xdg_paths() {
        let config_home = xdg_config_home();
        assert!(config_home.to_string_lossy().contains("AppData"));
        let state_home = xdg_state_home();
        assert!(state_home.to_string_lossy().contains("AppData"));
    }
}
