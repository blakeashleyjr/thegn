//! OS syscall seams for the host: everything `#[cfg(unix)]` / `#[cfg(windows)]`
//! that touches process control, signals, or raw handles lives behind this
//! module. Call sites stay platform-free; only `unix.rs` / `windows.rs` contain
//! the actual syscalls. Keep the seam *thin*: anything decidable without a
//! syscall belongs in portable code (see `thegn_core::shellinv` for the shell
//! dialect logic).
//!
//! Semantics notes for the per-OS impls:
//! * "terminate" is best-effort and asynchronous — unix delivers `SIGTERM`
//!   (catchable), Windows `TerminateProcess`/`TerminateJobObject` (hard kill;
//!   no graceful window).
//! * [`spawn_grouped`] puts the child in a real pgid on unix (`setpgid` +
//!   `killpg`) and a kill-on-close Job Object on Windows — there, dropping the
//!   last [`GroupHandle`] also reaps the tree (orphan hygiene beyond pgids).

mod gate_socket;
pub(crate) use gate_socket::{SocketScan, scan_for_socket};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;

// Test-only like its one caller, `lead::keychain`.
#[cfg(test)]
pub(crate) mod keychain;

mod tcp_socket;
pub(crate) use tcp_socket::configure_tcp_stream;

#[cfg(all(test, unix))]
#[path = "forward_bridge_tests.rs"]
mod forward_bridge_tests;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

/// Whether this host can read the unified macOS log stream used for Seatbelt
/// violations. Keep the OS selection here so daemon call sites stay portable.
pub(crate) const fn seatbelt_log_supported() -> bool {
    #[cfg(target_os = "macos")]
    {
        true
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "../lead/netbridge.rs"]
mod lead_netbridge;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn run_lead_netbridge(args: &[String]) -> anyhow::Result<i32> {
    lead_netbridge::run_from_args(args)
}

pub(crate) fn lead_sandbox_available() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    let (bwrap, seatbelt) = (thegn_core::lead_sandbox::bwrap_available(), false);
    #[cfg(target_os = "macos")]
    let (bwrap, seatbelt) = (false, unix::seatbelt_available());
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let (bwrap, seatbelt) = (false, false);
    thegn_core::lead_sandbox::sandbox_available_for(std::env::consts::OS, bwrap, seatbelt)
}

#[cfg(all(test, unix))]
pub(crate) fn symlink_dir_for_test(
    target: &std::path::Path,
    link: &std::path::Path,
) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(all(test, unix))]
#[path = "nav_tests.rs"]
mod nav_tests;

#[cfg(all(test, windows))]
pub(crate) fn symlink_dir_for_test(
    target: &std::path::Path,
    link: &std::path::Path,
) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(target, link)
}

pub(crate) fn unix_socket_live(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        unix::unix_socket_live(path)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

pub(crate) fn terminal_input_error_is_lost(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        unix::terminal_input_error_is_lost(error)
    }
    #[cfg(windows)]
    {
        windows::terminal_input_error_is_lost(error)
    }
    #[cfg(not(any(unix, windows)))]
    {
        error.kind() == std::io::ErrorKind::UnexpectedEof
    }
}

pub(crate) mod scrub {
    use std::fs::{File, Metadata};

    pub(crate) fn same_file(left: &Metadata, right: &Metadata) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            left.dev() == right.dev() && left.ino() == right.ino()
        }
        #[cfg(not(unix))]
        {
            left.len() == right.len() && left.modified().ok() == right.modified().ok()
        }
    }

    pub(crate) fn preserve_mode(metadata: &Metadata, file: &File) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(
                metadata.permissions().mode(),
            ))
        }
        #[cfg(not(unix))]
        {
            let _ = (metadata, file);
            Ok(())
        }
    }
}

pub(crate) fn create_private_file_new(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        unix::create_private_file_new(path)
    }
    #[cfg(windows)]
    {
        windows::create_private_file_new(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "test-only Linux proc metadata helper runs off the event loop"
)]
pub(crate) fn proc_process_metadata(
    pid: u32,
) -> Option<(std::process::Output, std::process::Output)> {
    #[cfg(target_os = "linux")]
    {
        let cmdline = std::process::Command::new("cat")
            .arg(format!("/proc/{pid}/cmdline"))
            .output()
            .ok()?;
        let environ = std::process::Command::new("cat")
            .arg(format!("/proc/{pid}/environ"))
            .output()
            .ok()?;
        Some((cmdline, environ))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

#[cfg(test)]
pub(crate) const PROC_PROCESS_METADATA_SUPPORTED: bool = cfg!(target_os = "linux");

/// Mark an extracted agent hook executable without leaking OS-specific mode
/// handling into host provisioning. Windows relies on its native file policy.
pub(crate) fn set_owner_executable(_path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(_path, std::fs::Permissions::from_mode(0o700))
    }
    #[cfg(not(unix))]
    {
        Ok(())
    }
}

/// The path named by raw `git -z` output. Unix paths are arbitrary bytes; other
/// platforms only carry UTF-8 paths through git's output.
pub(crate) fn path_from_git_bytes(bytes: &[u8]) -> anyhow::Result<std::path::PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(std::path::PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        use anyhow::Context as _;
        Ok(std::path::PathBuf::from(
            std::str::from_utf8(bytes).context("non-UTF-8 path in git output")?,
        ))
    }
}

#[cfg(all(test, unix))]
pub(crate) fn non_utf8_root_for_test(parent: &std::path::Path) -> Option<std::path::PathBuf> {
    use std::os::unix::ffi::OsStringExt as _;

    let root = parent.join(std::ffi::OsString::from_vec(b"repo-\xff".to_vec()));
    match std::fs::create_dir(&root) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => return None,
        Err(error) => panic!("could not create non-UTF-8 fixture directory: {error}"),
    }
    let canonical = root
        .canonicalize()
        .expect("created non-UTF-8 fixture directory must canonicalize");
    if canonical.file_name() != root.file_name() {
        std::fs::remove_dir(&root).expect("unsupported fixture directory must be removable");
        None
    } else {
        Some(canonical)
    }
}

#[cfg(all(test, not(unix)))]
pub(crate) fn non_utf8_root_for_test(_parent: &std::path::Path) -> Option<std::path::PathBuf> {
    None
}

#[cfg(all(test, unix))]
#[test]
fn path_from_git_bytes_preserves_non_utf8_root_bytes() {
    use std::os::unix::ffi::OsStrExt as _;

    let path = path_from_git_bytes(b"repo-\xff").expect("Unix paths accept arbitrary bytes");
    assert_eq!(path.as_os_str().as_bytes(), b"repo-\xff");
}

/// The bytes of an OS string for stable hashing: the raw bytes on unix, the
/// lossy UTF-8 form elsewhere.
pub(crate) fn os_str_hash_bytes(value: &std::ffi::OsStr) -> std::borrow::Cow<'_, [u8]> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        std::borrow::Cow::Borrowed(value.as_bytes())
    }
    #[cfg(not(unix))]
    {
        std::borrow::Cow::Owned(value.to_string_lossy().into_owned().into_bytes())
    }
}

/// A canonical path without the Windows verbatim prefix (`\\?\`, `\\?\UNC\`),
/// so it hashes like the spelling a shell prints; unchanged elsewhere.
pub(crate) fn without_verbatim_prefix(path: std::path::PathBuf) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        let canonical = path.to_string_lossy();
        if let Some(ordinary) = canonical.strip_prefix(r"\\?\UNC\") {
            std::path::PathBuf::from(format!(r"\\{ordinary}"))
        } else if let Some(ordinary) = canonical.strip_prefix(r"\\?\") {
            std::path::PathBuf::from(ordinary)
        } else {
            path.clone()
        }
    }
    #[cfg(not(windows))]
    {
        path
    }
}

/// The full permission bits (`mode & 0o7777`, including setuid/setgid/sticky)
/// that an archive of the file would preserve, or `None` where the OS has none.
pub(crate) fn archived_mode_bits(metadata: &std::fs::Metadata) -> Option<u32> {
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

/// Whether the job shim's wrapper scripts and `exec` hand-off exist on this OS.
pub(crate) const JOB_SHIM_SUPPORTED: bool = cfg!(unix);

/// True when `path` is something the job shim may run: an executable file on
/// unix, a file (or its `.exe` sibling) elsewhere.
pub(crate) fn is_runnable_tool(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file() || path.with_extension("exe").is_file()
    }
}

/// Make a job-shim wrapper script executable (mode 0755 on unix; no-op
/// elsewhere, where the wrappers are never written).
#[allow(dead_code)]
pub(crate) fn make_shim_executable(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Run the real tool with `PATH` replaced: `exec` on unix (the tool owns the
/// terminal and signals); spawn, wait and exit with its status elsewhere.
pub(crate) fn exec_tool(
    real: &std::path::Path,
    args: &[String],
    path: &std::ffi::OsStr,
    fallback_code: i32,
) -> anyhow::Result<()> {
    let mut command = std::process::Command::new(real);
    command.args(args).env("PATH", path);
    exec_command(command, fallback_code)
}

/// Hand off the current CLI process to a command and preserve its exit status.
pub(crate) fn exec_command(
    mut command: std::process::Command,
    fallback_code: i32,
) -> anyhow::Result<()> {
    use anyhow::Context;
    let program = command.get_program().to_string_lossy().into_owned();
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let _ = fallback_code;
        Err(command.exec()).with_context(|| format!("cannot run {program}"))
    }
    #[cfg(not(unix))]
    {
        #[expect(
            clippy::disallowed_methods,
            reason = "CLI handoff runs before the event loop starts"
        )]
        let status = command
            .status()
            .with_context(|| format!("cannot run {program}"))?;
        std::process::exit(status.code().unwrap_or(fallback_code));
    }
}

/// Execute without the platform's implicit text-script or command-shell fallback.
pub(crate) fn exec_command_noshell(
    command: std::process::Command,
    fallback_code: i32,
) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let _ = fallback_code;

        let program = command.get_program();
        let program_c = CString::new(program.as_bytes())?;
        let mut args = vec![program_c.clone()];
        args.extend(
            command
                .get_args()
                .map(|arg| CString::new(arg.as_bytes()))
                .collect::<Result<Vec<_>, _>>()?,
        );
        let argv: Vec<_> = args
            .iter()
            .map(|arg| arg.as_ptr())
            .chain(std::iter::once(std::ptr::null()))
            .collect();
        let mut environment: std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString> =
            std::env::vars_os().collect();
        for (key, value) in command.get_envs() {
            if let Some(value) = value {
                environment.insert(key.to_owned(), value.to_owned());
            } else {
                environment.remove(key);
            }
        }
        let env: Vec<CString> = environment
            .iter()
            .map(|(key, value)| {
                let mut pair = key.as_os_str().as_bytes().to_vec();
                pair.push(b'=');
                pair.extend_from_slice(value.as_os_str().as_bytes());
                CString::new(pair)
            })
            .collect::<Result<_, _>>()?;
        let envp: Vec<_> = env
            .iter()
            .map(|value| value.as_ptr())
            .chain(std::iter::once(std::ptr::null()))
            .collect();
        let candidates = noshell_candidates(
            program,
            environment
                .get(std::ffi::OsStr::new("PATH"))
                .map(std::ffi::OsString::as_os_str),
        );
        let bare_name = !program.as_bytes().contains(&b'/');
        let mut last_error = None;
        for candidate in candidates {
            let Ok(candidate) = CString::new(candidate.as_os_str().as_bytes()) else {
                continue;
            };
            // Direct execve deliberately returns ENOEXEC for scripts without a
            // shebang; it never asks a shell to interpret the file.
            let result = unsafe { libc::execve(candidate.as_ptr(), argv.as_ptr(), envp.as_ptr()) };
            if result == -1 {
                let error = std::io::Error::last_os_error();
                // Like execvp: in a PATH search a missing entry or a PATH element
                // that is not a directory means "not here". An explicit path
                // reports its own error, including ENOTDIR.
                let not_here = if bare_name {
                    matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR))
                } else {
                    error.raw_os_error() == Some(libc::ENOENT)
                };
                if !not_here {
                    last_error = Some(error);
                }
            }
        }
        Err(last_error
            .unwrap_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("{} not found", program.to_string_lossy()),
                )
            })
            .into())
    }
    #[cfg(not(unix))]
    {
        let program = std::path::Path::new(command.get_program());
        let path = command
            .get_envs()
            .find_map(|(key, value)| {
                (key == std::ffi::OsStr::new("PATH")).then(|| value.map(std::ffi::OsStr::to_owned))
            })
            .flatten()
            .or_else(|| std::env::var_os("PATH"))
            .unwrap_or_default();
        let mut candidates = vec![program.to_path_buf()];
        if program.extension().is_none() {
            for dir in std::env::split_paths(&path) {
                candidates.extend([
                    dir.join(program).with_extension("bat"),
                    dir.join(program).with_extension("cmd"),
                ]);
            }
        }
        let shell_script = candidates.iter().find(|candidate| candidate.is_file());
        if let Some(candidate) = shell_script {
            let ext = candidate
                .extension()
                .and_then(std::ffi::OsStr::to_str)
                .unwrap_or_default();
            anyhow::ensure!(
                !ext.eq_ignore_ascii_case("bat") && !ext.eq_ignore_ascii_case("cmd"),
                "refusing implicit command-shell execution for {}",
                candidate.display()
            );
        }
        exec_command(command, fallback_code)
    }
}

/// The files `exec_command_noshell` tries, in order, for `program` under the
/// child's `PATH`. An empty program names nothing. An unset `PATH` searches
/// glibc's `execvp` default (`/bin:/usr/bin`) rather than splitting an empty
/// string, which would name `./program` in the current directory.
#[cfg(unix)]
fn noshell_candidates(
    program: &std::ffi::OsStr,
    path: Option<&std::ffi::OsStr>,
) -> Vec<std::path::PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    if program.is_empty() {
        return Vec::new();
    }
    if program.as_bytes().contains(&b'/') {
        return vec![program.into()];
    }
    std::env::split_paths(path.unwrap_or(std::ffi::OsStr::new("/bin:/usr/bin")))
        .map(|dir| dir.join(program))
        .collect()
}

#[cfg(all(test, unix))]
mod noshell_tests {
    use super::*;
    use std::ffi::OsStr;
    use std::path::PathBuf;

    #[test]
    fn unset_path_never_searches_the_current_directory() {
        let candidates = noshell_candidates(OsStr::new("tool"), None);
        assert_eq!(
            candidates,
            [PathBuf::from("/bin/tool"), PathBuf::from("/usr/bin/tool")]
        );
        assert!(candidates.iter().all(|candidate| candidate.is_absolute()));
    }

    #[test]
    fn empty_program_names_no_candidate() {
        assert!(noshell_candidates(OsStr::new(""), Some(OsStr::new("/usr/bin"))).is_empty());
    }

    #[test]
    fn explicit_path_and_search_path_are_kept() {
        assert_eq!(
            noshell_candidates(OsStr::new("./tool"), None),
            [PathBuf::from("./tool")]
        );
        assert_eq!(
            noshell_candidates(OsStr::new("tool"), Some(OsStr::new("/a:/b"))),
            [PathBuf::from("/a/tool"), PathBuf::from("/b/tool")]
        );
    }

    #[test]
    fn empty_path_and_empty_elements_name_the_current_directory() {
        assert_eq!(
            noshell_candidates(OsStr::new("tool"), Some(OsStr::new(""))),
            [PathBuf::from("tool")]
        );
        assert_eq!(
            noshell_candidates(OsStr::new("tool"), Some(OsStr::new("/a::/b"))),
            [
                PathBuf::from("/a/tool"),
                PathBuf::from("tool"),
                PathBuf::from("/b/tool")
            ]
        );
    }

    #[test]
    fn explicit_path_through_a_file_reports_enotdir() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("file");
        std::fs::write(&file, b"").unwrap();
        let command = std::process::Command::new(file.join("tool"));
        let error = exec_command_noshell(command, 1).unwrap_err();
        let io = error
            .downcast_ref::<std::io::Error>()
            .expect("launch failure is an io error");
        assert_eq!(io.raw_os_error(), Some(libc::ENOTDIR), "{io}");
    }

    #[test]
    fn a_path_entry_that_is_a_file_reports_not_found() {
        // Every candidate fails with ENOTDIR, so nothing is executed.
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("not-a-directory");
        std::fs::write(&file, b"").unwrap();
        let mut command = std::process::Command::new("thegn-missing-tool");
        command.env("PATH", &file);
        let error = exec_command_noshell(command, 1).unwrap_err();
        let io = error
            .downcast_ref::<std::io::Error>()
            .expect("launch failure is an io error");
        assert_eq!(io.kind(), std::io::ErrorKind::NotFound, "{io}");
    }
}

#[cfg(test)]
pub(crate) fn write_instance_fixture(path: &std::path::Path) -> std::io::Result<bool> {
    std::fs::create_dir_all(path.parent().unwrap_or_else(|| std::path::Path::new(".")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, b"#!/bin/sh\nprintf '%s\\n' \"$HOME\" \"$THEGN_BIN\" \"${THEGN_CONFIG_DIR-}\" \"${THEGN_CONTROL_SOCKET-}\" \"${XDG_STATE_HOME-}\" \"${THEGN_CHANNEL-}\" \"${THEGN_DIR-}\" \"$1\"\nexit 19\n")?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        Ok(true)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(false)
    }
}

/// Prepare the Unix-only world-readable invitation fixture. Returns `false`
/// on platforms where Unix permission bits do not apply.
#[cfg(all(test, feature = "iroh"))]
pub(crate) fn make_world_readable_for_test(path: &std::path::Path) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        unix::make_world_readable_for_test(path)?;
        Ok(true)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(false)
    }
}

/// Bind a PTY child's process-tree identity before its reaper starts. Failure
/// is represented as `None`; callers then use the child's own killer handle.
#[cfg(unix)]
pub(crate) fn pty_group(child: &dyn portable_pty::Child) -> Option<GroupHandle> {
    child
        .process_id()
        .filter(|pid| *pid > 0 && *pid <= i32::MAX as u32)
        .map(|pid| GroupHandle::from_pid(pid as i32))
}

#[cfg(windows)]
pub(crate) fn pty_group(child: &dyn portable_pty::Child) -> Option<GroupHandle> {
    windows::pty_group(child)
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn pty_group(_child: &dyn portable_pty::Child) -> Option<GroupHandle> {
    None
}

#[cfg(unix)]
pub(crate) fn pty_child_exited(child: &mut dyn portable_pty::Child) -> std::io::Result<bool> {
    unix::pty_child_exited(child)
}

#[cfg(windows)]
pub(crate) fn pty_child_exited(child: &mut dyn portable_pty::Child) -> std::io::Result<bool> {
    child.try_wait().map(|status| status.is_some())
}

/// Suspend a PTY process group only on transports with an owned, signalable
/// group. Other platforms fail closed instead of claiming resumability.
pub(crate) const fn pty_group_suspend_supported() -> bool {
    cfg!(target_os = "linux")
}

pub(crate) fn suspend_pty_group(group: &GroupHandle) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        unix::set_pty_group_stopped(group, true)
    }
    #[cfg(not(unix))]
    {
        let _ = group;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "PTY process-group suspension is unsupported on this transport",
        ))
    }
}

/// Resume a PTY process group previously stopped by this owner.
pub(crate) fn resume_pty_group(group: &GroupHandle) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        unix::set_pty_group_stopped(group, false)
    }
    #[cfg(not(unix))]
    {
        let _ = group;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "PTY process-group resume is unsupported on this transport",
        ))
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn pty_child_exited(child: &mut dyn portable_pty::Child) -> std::io::Result<bool> {
    child.try_wait().map(|status| status.is_some())
}

/// The account (passwd) home directory, independent of `$HOME` (which agent
/// shells repoint at a profile dir). `None` where unavailable.
#[cfg(unix)]
pub(crate) fn account_home() -> Option<std::path::PathBuf> {
    unix::account_home()
}

#[cfg(not(unix))]
pub(crate) fn account_home() -> Option<std::path::PathBuf> {
    None
}

/// Stable account identity for local audit records.
#[cfg(unix)]
pub(crate) fn current_actor_identity() -> Option<String> {
    unix::current_actor_identity()
}

/// Stable account identity for local audit records.
#[cfg(windows)]
pub(crate) fn current_actor_identity() -> Option<String> {
    windows::current_actor_identity()
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn current_actor_identity() -> Option<String> {
    None
}

/// Shared bounded grace interval after a PTY group receives its termination
/// request. Windows uses an immediate Job Object terminate and needs no wait.
#[cfg(unix)]
pub(crate) fn pty_term_grace() -> std::time::Duration {
    std::time::Duration::from_millis(300)
}

#[cfg(not(unix))]
pub(crate) fn pty_term_grace() -> std::time::Duration {
    std::time::Duration::ZERO
}

/// Return the process-start identity used by the model-proxy pid state.
///
/// Unix implementations must return a real identity and callers must treat
/// `None` as "do not signal". Windows deliberately remains PID-only in this
/// lane; its equivalent start-time binding is a follow-up to THE-159.
#[cfg(unix)]
pub fn proxy_process_start_time(pid: u32) -> Option<u64> {
    unix::proxy_process_start_time(pid)
}

#[cfg(not(unix))]
pub fn proxy_process_start_time(_pid: u32) -> Option<u64> {
    None
}

/// Return the kernel boot identity used to scope Linux process start ticks.
#[cfg(target_os = "linux")]
pub fn process_boot_id() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|boot_id| boot_id.trim().to_owned())
        .filter(|boot_id| !boot_id.is_empty())
}

/// Non-Linux platforms do not expose the Linux boot identity used by status snapshots.
#[cfg(not(target_os = "linux"))]
pub fn process_boot_id() -> Option<String> {
    None
}

/// Whether this platform requires a process-start identity before proxy state
/// can be published. Unix is fail-closed; Windows is intentionally deferred.
#[cfg(unix)]
pub fn proxy_identity_required() -> bool {
    true
}

#[cfg(not(unix))]
pub fn proxy_identity_required() -> bool {
    false
}

/// Stable identity captured from an opened cleanup file. The device/inode
/// pair identifies the object and `links` detects a hard-link change before
/// automatic unlinking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CleanupFileIdentity {
    pub(crate) device: u64,
    pub(crate) inode: u64,
    pub(crate) links: u64,
}

/// Open one regular entry relative to an already-pinned parent directory.
/// `parent_path` is used only on platforms without an openat equivalent; the
/// caller still retains and validates the parent descriptor for the operation.
pub(crate) fn open_cleanup_file_at(
    parent: &std::fs::File,
    parent_path: &std::path::Path,
    name: &std::ffi::OsStr,
) -> std::io::Result<std::fs::File> {
    platform_open_cleanup_file_at(parent, parent_path, name)
}

pub(crate) fn cleanup_file_identity(file: &std::fs::File) -> std::io::Result<CleanupFileIdentity> {
    platform_cleanup_file_identity(file)
}

/// Stable identity for a state backup candidate, when this platform exposes
/// device and inode metadata.
pub(crate) fn state_backup_identity(metadata: &std::fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

/// Refuse cleanup when a backup contains a hard link to the live state DB.
pub(crate) fn contains_live_state_alias(
    path: &std::path::Path,
    state_dir: &std::path::Path,
) -> anyhow::Result<bool> {
    #[cfg(unix)]
    {
        fn visit(path: &std::path::Path, live: &[std::fs::Metadata]) -> anyhow::Result<bool> {
            use std::os::unix::fs::MetadataExt;
            let metadata = std::fs::symlink_metadata(path)?;
            if live.iter().any(|candidate| {
                candidate.dev() == metadata.dev() && candidate.ino() == metadata.ino()
            }) {
                return Ok(true);
            }
            if metadata.is_dir() {
                for entry in std::fs::read_dir(path)? {
                    if visit(&entry?.path(), live)? {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }

        let live = ["thegn.db", "thegn.db-wal", "thegn.db-shm"]
            .into_iter()
            .filter_map(|name| std::fs::metadata(state_dir.join(name)).ok())
            .collect::<Vec<_>>();
        visit(path, &live)
    }
    #[cfg(not(unix))]
    {
        let _ = (path, state_dir);
        Ok(false)
    }
}

/// Remove the already-revalidated entry without resolving a fresh parent
/// pathname. Unix uses `unlinkat`; Windows deletes the validated file handle.
pub(crate) fn unlink_cleanup_file_at(
    parent: &std::fs::File,
    parent_path: &std::path::Path,
    name: &std::ffi::OsStr,
    file: &std::fs::File,
) -> std::io::Result<()> {
    platform_unlink_cleanup_file_at(parent, parent_path, name, file)
}

/// Terminate the proxy only after the platform has revalidated its identity.
/// The Windows branch is intentionally the existing PID-only behavior with
/// the shared positive-range guard; Windows PID-reuse binding is follow-up
/// work, not silently claimed by this fix.
#[cfg(unix)]
pub fn terminate_proxy_pid(pid: u32, expected_start_time: Option<u64>) -> bool {
    unix::terminate_proxy_pid(pid, expected_start_time)
}

#[cfg(windows)]
pub fn terminate_proxy_pid(pid: u32, _expected_start_time: Option<u64>) -> bool {
    if pid == 0 || pid > i32::MAX as u32 || !pid_alive(i64::from(pid)) {
        return false;
    }
    terminate_pid(pid);
    true
}

#[cfg(not(any(unix, windows)))]
pub fn terminate_proxy_pid(_pid: u32, _expected_start_time: Option<u64>) -> bool {
    false
}

/// A signal the monitor's Processes tab can deliver to a selected pid.
///
/// Unix exposes the supported single-process signals in the menu. Windows
/// exposes only termination; `signal_identity()` rejects other variants
/// before opening the target process. See [`signal_identity()`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    windows,
    allow(
        dead_code,
        reason = "the Windows menu offers terminate only; the other variants are unix signals"
    )
)]
pub enum ProcSignal {
    /// Graceful termination request (unix `SIGTERM`; Windows hard terminate).
    Terminate,
    /// Forceful kill (unix `SIGKILL`; Windows hard terminate).
    Kill,
    /// Hangup (`SIGHUP`).
    Hangup,
    /// Interrupt (`SIGINT`).
    Interrupt,
    /// Stop (`SIGSTOP`).
    Stop,
    /// Continue (`SIGCONT`).
    Continue,
}

/// Return the actual parent pid of this process where the platform exposes it.
/// The process sampler can omit this process from its bounded top-N snapshot.
#[cfg(unix)]
pub(crate) fn parent_pid() -> Option<u32> {
    Some(std::os::unix::process::parent_id())
}

#[cfg(not(unix))]
pub(crate) fn parent_pid() -> Option<u32> {
    None
}

impl ProcSignal {
    /// Short signal name without the `SIG` prefix.
    pub fn label(self) -> &'static str {
        match self {
            Self::Terminate => "TERM",
            Self::Kill => "KILL",
            Self::Hangup => "HUP",
            Self::Interrupt => "INT",
            Self::Stop => "STOP",
            Self::Continue => "CONT",
        }
    }

    /// Letter used to choose this signal from the monitor menu.
    pub fn menu_key(self) -> char {
        match self {
            Self::Terminate => 't',
            Self::Interrupt => 'i',
            Self::Hangup => 'h',
            Self::Kill => 'k',
            Self::Stop => 's',
            Self::Continue => 'c',
        }
    }

    /// Signals shown in the monitor menu on the current platform.
    pub fn menu() -> &'static [ProcSignal] {
        #[cfg(windows)]
        const MENU: &[ProcSignal] = &[ProcSignal::Terminate];
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        const MENU: &[ProcSignal] = &[
            ProcSignal::Terminate,
            ProcSignal::Interrupt,
            ProcSignal::Hangup,
            ProcSignal::Kill,
            ProcSignal::Stop,
            ProcSignal::Continue,
        ];
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        const MENU: &[ProcSignal] = &[ProcSignal::Terminate];
        MENU
    }

    /// Whether choosing this signal requires the monitor's explicit `y`.
    pub fn needs_confirm(self) -> bool {
        matches!(self, Self::Kill | Self::Stop)
            || (cfg!(windows) && matches!(self, Self::Terminate))
    }
}

mod signal_identity;
pub use signal_identity::{
    ProcStart, ProcessIdentity, SignalError, process_start_ticks, signal_identity,
};
mod priority;
pub(crate) use priority::{
    IONICE_SUPPORTED, IoClass, PriorityError, current_nice, get_ioprio, get_nice, set_ioprio,
    set_nice,
};

/// Bounded, self-process thread attribution for the opt-in perf rollup.
pub(crate) mod thread_census;
#[cfg(target_os = "linux")]
mod udisks_smart_linux;

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiskHealth {
    pub(crate) name: String,
    pub(crate) serial_last4: Option<String>,
    pub(crate) health: Option<String>,
    pub(crate) critical_warning: Option<Vec<String>>,
    pub(crate) percent_used: Option<u64>,
    pub(crate) available_spare: Option<u64>,
    pub(crate) spare_threshold: Option<u64>,
    pub(crate) data_read_bytes: Option<u64>,
    pub(crate) data_written_bytes: Option<u64>,
    pub(crate) power_on_hours: Option<u64>,
    pub(crate) power_cycles: Option<u64>,
    pub(crate) unsafe_shutdowns: Option<u64>,
    pub(crate) media_errors: Option<u64>,
    pub(crate) ata_bad_sectors: Option<u64>,
    pub(crate) temperature_c: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DiskHealthReport {
    #[cfg(target_os = "linux")]
    Available(Vec<DiskHealth>),
    Unavailable(String),
    #[cfg(target_os = "linux")]
    Degraded {
        drives: Vec<DiskHealth>,
        reason: String,
    },
}

#[cfg(target_os = "linux")]
pub(crate) fn disk_health(deadline: std::time::Duration) -> DiskHealthReport {
    udisks_smart_linux::disk_health(deadline)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn disk_health(_deadline: std::time::Duration) -> DiskHealthReport {
    DiskHealthReport::Unavailable("unsupported on this platform".to_string())
}

/// Render the platform-specific disk health result for `doctor` without
/// exposing Linux-only report variants or drive fields at the command surface.
pub(crate) fn disk_health_report_lines(report: DiskHealthReport) -> Vec<String> {
    let mut lines = Vec::new();
    match report {
        DiskHealthReport::Unavailable(reason) => {
            lines.push(format!("  health: n/a (udisks2 unavailable): {reason}"));
        }
        #[cfg(target_os = "linux")]
        DiskHealthReport::Degraded { drives, reason } => {
            lines.push(format!("  health: partial ({reason})"));
            append_disk_health_lines(&mut lines, drives);
        }
        #[cfg(target_os = "linux")]
        DiskHealthReport::Available(drives) if drives.is_empty() => {
            lines.push("  health: n/a (udisks2 unavailable): no drives reported".to_string());
        }
        #[cfg(target_os = "linux")]
        DiskHealthReport::Available(drives) => append_disk_health_lines(&mut lines, drives),
    }
    lines
}

#[cfg(target_os = "linux")]
fn append_disk_health_lines(lines: &mut Vec<String>, drives: Vec<DiskHealth>) {
    for drive in drives {
        let serial = drive.serial_last4.as_deref().unwrap_or("n/a");
        let health = drive.health.as_deref().unwrap_or("n/a");
        let warning = drive.critical_warning.as_ref().map_or_else(
            || "n/a".to_string(),
            |warnings| {
                if warnings.is_empty() {
                    "none".to_string()
                } else {
                    warnings.join(", ")
                }
            },
        );
        lines.push(format!(
            "  {} serial …{} health {health} critical-warning {warning}",
            drive.name, serial
        ));
        lines.push(format!(
            "    wear {}% spare {}/{} read {} B written {} B",
            optional_metric(drive.percent_used),
            optional_metric(drive.available_spare),
            optional_metric(drive.spare_threshold),
            optional_metric(drive.data_read_bytes),
            optional_metric(drive.data_written_bytes),
        ));
        lines.push(format!(
            "    power {} h cycles {} unsafe-shutdowns {} media-errors {} ATA-bad-sectors {} temperature {} °C",
            optional_metric(drive.power_on_hours),
            optional_metric(drive.power_cycles),
            optional_metric(drive.unsafe_shutdowns),
            optional_metric(drive.media_errors),
            optional_metric(drive.ata_bad_sectors),
            drive
                .temperature_c
                .map_or_else(|| "n/a".to_string(), |value| value.to_string()),
        ));
    }
}

#[cfg(target_os = "linux")]
fn optional_metric(value: Option<u64>) -> String {
    value.map_or_else(|| "n/a".to_string(), |value| value.to_string())
}

/// Live per-process introspection (pane cwd / foreground job / argv). Unlike the
/// rest of this module the split is Linux-vs-macOS-vs-other rather than
/// unix-vs-windows, because `/proc` is a Linux facility, not a POSIX one.
pub(crate) mod proc;

/// Per-thread scheduler quality-of-service. macOS-only in effect (it is what
/// steers a thread to the efficiency cores on Apple silicon); a no-op elsewhere.
pub(crate) mod qos;

/// Per-thread, process, and reaped-child CPU clocks.
pub(crate) mod cpu_clock;

pub(crate) mod sound;
pub(crate) mod sound_process;

/// Network/userspace filesystem classification (can a watch be trusted here?).
pub(crate) mod fs_kind;

// THE-505 opened config-source adapter; intentionally unwired until review.
#[allow(dead_code)]
pub(crate) mod config_file_capture;

// Standalone THE-603 helper; no production launch/startup callers yet.
#[allow(dead_code)]
pub(crate) mod state_db_capture;

/// Physical identity and nonblocking ownership checks for local gate state.
pub(crate) mod gate_path;

/// Descriptor-relative no-symlink open for a regular file beneath a root.
pub(crate) mod open_beneath;
pub(crate) mod private_fs;

/// Secrets passed through an inherited descriptor instead of the environment.
pub(crate) mod secret_handoff;

/// Private custody of the merge queue's temp bundle (per-OS exclusive creation
/// and identity-verified cleanup); `merge_remote.rs` stays platform-free.
pub(crate) mod bundle_custody;

/// Bounded, reaped execution of an unattended validation command (unix group
/// runner; refused off unix) so `daemon/stage_executor.rs` stays platform-free.
pub(crate) mod bounded_validation;

#[cfg(all(test, unix))]
#[path = "../../../../test/support/owned_test_child.rs"]
pub(crate) mod owned_test_child;

/// Platform-owned details for the daemon's local administrative endpoint.
/// The doctor owns presentation; this seam owns the OS identity primitive and
/// endpoint-hardening check that give those labels their meaning.
pub(crate) struct LocalControlSecurity {
    pub(crate) auth: &'static str,
    pub(crate) peer_identity: &'static str,
    pub(crate) hardening: &'static str,
    pub(crate) error: Option<String>,
}

#[cfg(test)]
pub(crate) fn test_assert_owner_only_permissions(
    file: &std::path::Path,
    directory: &std::path::Path,
) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        assert_eq!(
            std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(directory).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    #[cfg(not(unix))]
    {
        let _ = (file, directory);
    }
}

/// Whether `path` is an executable identity safe to run on a keypress: a regular
/// file (symlinks resolved) that is executable and not group/world-writable.
pub(crate) fn exe_admitted(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        mode & 0o111 != 0 && mode & 0o022 == 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Whether any execute bit is set. Without mode bits every file counts.
pub(crate) fn has_exec_bits(_permissions: &std::fs::Permissions) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        _permissions.mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Open read-only without blocking on a FIFO or following a final symlink.
/// Callers still verify that the opened handle is a regular file.
pub(crate) fn open_read_nonblocking_nofollow(
    path: &std::path::Path,
) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_NOFOLLOW)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        #[cfg(windows)]
        {
            use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
            // FILE_FLAG_OPEN_REPARSE_POINT asks CreateFile to open the link
            // itself. Reject reparse points from that same handle's metadata.
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)?;
            if file.metadata()?.file_attributes() & 0x0400 != 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "refusing final reparse point",
                ));
            }
            Ok(file)
        }
        #[cfg(not(windows))]
        {
            let meta = std::fs::symlink_metadata(path)?;
            if meta.file_type().is_symlink() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "refusing final symlink",
                ));
            }
            std::fs::File::open(path)
        }
    }
}

/// Persist a small recoverable cache value owner-only: the parent is made a
/// private (0700) directory and the file is published (0600) by an atomic
/// same-directory replace. A symlinked final entry is replaced, never followed,
/// and a symlinked parent is refused.
pub(crate) fn write_state_file(path: &std::path::Path, value: &str) {
    let Some(parent) = path.parent() else {
        tracing::debug!(path = %path.display(), "state file has no parent directory");
        return;
    };
    #[cfg(test)]
    crate::testenv::refuse_real_state_write(path, "state file");
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        tracing::debug!(path = %path.display(), "state file has no UTF-8 file name");
        return;
    };
    let Some(anchor) = parent.parent() else {
        tracing::debug!(path = %path.display(), "state file parent has no trusted anchor");
        return;
    };
    let Some(rel) = parent.file_name() else {
        tracing::debug!(path = %path.display(), "state file parent has no directory name");
        return;
    };
    if !anchor.exists()
        && let Err(error) = thegn_core::fsperm::ensure_private_dir(anchor)
    {
        tracing::debug!(%error, path = %path.display(), "state file anchor is not a private directory");
        return;
    }
    let dir = match thegn_core::fsperm::ensure_private_dir_beneath(
        anchor,
        std::path::Path::new(rel),
    ) {
        Ok(dir) => dir,
        Err(error) => {
            tracing::debug!(%error, path = %path.display(), "state file parent is not a private directory");
            return;
        }
    };
    if let Err(error) = dir.write_owner_only_atomic(name, value.as_bytes()) {
        tracing::debug!(%error, path = %path.display(), "state file write failed");
    }
}

/// Remove a state file written by `write_state_file`. A missing parent or
/// entry is already the removed state; existing components are walked without
/// following a symlink, and nothing is created. An existing owner directory is
/// repaired to owner-only before unlinking, and a successful removal syncs the
/// directory.
pub(crate) fn remove_state_file(path: &std::path::Path) {
    #[cfg(test)]
    crate::testenv::refuse_real_state_write(path, "state file");
    let (Some(parent), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return;
    };
    let (Some(anchor), Some(rel)) = (parent.parent(), parent.file_name()) else {
        return;
    };
    match thegn_core::fsperm::open_existing_dir_beneath(anchor, std::path::Path::new(rel)) {
        Ok(Some(dir)) => {
            // The writer used to restore owner-only permissions while
            // replacing the entry. Repair an existing loose or non-writable
            // directory before unlinking so a 0500 directory does not block
            // the close and a loose one does not stay loose.
            #[cfg(unix)]
            let repaired = dir.restrict_to_owner();
            #[cfg(not(unix))]
            let repaired = thegn_core::fsperm::restrict_dir_to_owner(dir.path());
            if let Err(error) = repaired {
                tracing::debug!(
                    %error,
                    path = %path.display(),
                    "state file parent permission repair failed"
                );
            }
            match dir.remove_file(name) {
                Ok(true) => {
                    // Match the atomic writer's directory durability: a crash
                    // after this close must not resurrect the open entry.
                    if let Err(error) = dir.sync() {
                        tracing::debug!(
                            %error,
                            path = %path.display(),
                            "state file directory sync failed"
                        );
                    }
                }
                Ok(false) => {}
                Err(error) => {
                    tracing::debug!(%error, path = %path.display(), "state file removal failed");
                }
            }
        }
        Ok(None) => {}
        Err(error) => {
            tracing::debug!(%error, path = %path.display(), "state file parent is not a directory");
        }
    }
}

/// A file name that is not valid UTF-8 (`caf\xe9.txt`), where the OS allows
/// one: Unix names are arbitrary bytes; Windows and others carry only Unicode.
#[cfg(test)]
pub(crate) fn test_non_utf8_file_name() -> Option<std::ffi::OsString> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(std::ffi::OsStr::from_bytes(b"caf\xe9.txt").to_os_string())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(test)]
pub(crate) fn test_symlink_supported() -> bool {
    cfg!(unix)
}

#[cfg(test)]
#[cfg_attr(not(unix), allow(unused_variables))]
pub(crate) fn test_symlink(
    original: &std::path::Path,
    link: &std::path::Path,
) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(original, link)
    }
    #[cfg(not(unix))]
    {
        Err(std::io::Error::other(
            "symlinks are not supported by this test",
        ))
    }
}

#[cfg(test)]
pub(crate) fn test_fifo_supported() -> bool {
    cfg!(unix)
}

#[cfg(test)]
pub(crate) fn test_fifo(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use nix::sys::stat::Mode;
        use nix::unistd::mkfifo;

        Ok(mkfifo(path, Mode::S_IRUSR | Mode::S_IWUSR)?)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(std::io::Error::other(
            "FIFOs are not supported by this test",
        ))
    }
}

/// Make a fixture unreadable where the host OS exposes owner mode bits, then
/// independently report whether the read was actually denied. This keeps
/// Unix-only permission setup out of portable source tests and avoids treating
/// a root-runner bypass as evidence that the scanner handled an error.
#[cfg(test)]
pub(crate) fn test_make_unreadable(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        if std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o0)).is_err() {
            return false;
        }
        std::fs::read(path).is_err()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

#[cfg(test)]
pub(crate) fn test_mode_bits_supported() -> bool {
    cfg!(unix)
}

#[cfg(test)]
#[cfg_attr(not(unix), allow(unused_variables))]
pub(crate) fn test_set_mode(path: &std::path::Path, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        Err(std::io::Error::other(
            "mode bits are not supported by this test",
        ))
    }
}

#[cfg(test)]
pub(crate) fn test_unix_socket_supported() -> bool {
    cfg!(unix)
}

#[cfg(test)]
#[cfg_attr(not(unix), allow(unused_variables))]
pub(crate) fn test_spawn_silent_socket(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let listener = std::os::unix::net::UnixListener::bind(path)?;
        let handle = thegn_core::thread_name::try_spawn_named("thegn-test-sock", move || {
            crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
            for stream in listener.incoming() {
                // Hold each connection open without replying to the probe.
                let _held = stream;
                std::thread::sleep(std::time::Duration::from_secs(30));
            }
        })?;
        drop(handle);
        Ok(())
    }
    #[cfg(not(unix))]
    {
        Err(std::io::Error::other(
            "Unix sockets are not supported by this test",
        ))
    }
}

/// A child output pipe with the platform operations needed by bounded gate
/// capture. Implementations live beside the OS handle APIs so capture code
/// does not grow platform cfgs or raw-handle bounds.
pub(crate) trait GatePipe: std::io::Read {
    fn set_nonblocking(&self) -> std::io::Result<()>;
    fn read_available(&mut self, bytes: &mut [u8]) -> std::io::Result<usize>;
}

#[cfg(not(any(unix, windows)))]
impl<R: std::io::Read> GatePipe for R {
    fn set_nonblocking(&self) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "gate pipe polling is unsupported on this platform",
        ))
    }

    fn read_available(&mut self, _bytes: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "gate pipe polling is unsupported on this platform",
        ))
    }
}

pub(crate) fn gate_pipe_nonblocking(pipe: &(impl GatePipe + ?Sized)) -> std::io::Result<()> {
    pipe.set_nonblocking()
}

pub(crate) fn gate_pipe_read(
    pipe: &mut (impl GatePipe + ?Sized),
    bytes: &mut [u8],
) -> std::io::Result<usize> {
    pipe.read_available(bytes)
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn gate_child_exited(_child: &mut std::process::Child) -> std::io::Result<bool> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "gate child observation is unsupported on this platform",
    ))
}

#[cfg(test)]
pub(crate) fn gate_test_shell(script: &str) -> Option<std::process::Command> {
    #[cfg(unix)]
    {
        let mut command = std::process::Command::new("sh");
        command.args(["-c", script]);
        Some(command)
    }
    #[cfg(not(unix))]
    {
        let _ = script;
        None
    }
}

/// An explicit POSIX shell for tests whose scripts use shell syntax. Keep OS
/// selection here so ordinary host test modules stay platform-neutral.
#[cfg(test)]
pub(crate) fn known_test_shell() -> Option<&'static str> {
    #[cfg(unix)]
    {
        Some("/bin/sh")
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Invalid UTF-8 path component for native-path regression tests.
#[cfg(test)]
pub(crate) fn non_utf8_path_component_for_test() -> Option<std::ffi::OsString> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(std::ffi::OsString::from_vec(vec![b'h', 0xff, b'm', b'e']))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Placeholder for targets without a process-group/job implementation. The
/// desktop dispatcher still drains its bounded channel there, but has no
/// platform notifier to launch.
#[cfg(not(any(unix, windows)))]
pub struct DesktopChild;

#[cfg(not(any(unix, windows)))]
impl DesktopChild {
    pub fn poll_exit(&mut self) -> std::io::Result<bool> {
        Ok(true)
    }

    pub fn terminate_and_wait(&mut self) -> std::io::Result<()> {
        Ok(())
    }

    pub fn reap_owned(&mut self) -> std::io::Result<()> {
        Ok(())
    }

    pub fn is_reaped(&self) -> bool {
        true
    }
}

/// Redirect process stderr to `thegn-stderr.log` in the configured log
/// directory (`[log] dir` / `THEGN_LOG_DIR`, default
/// `$XDG_STATE_HOME/thegn/logs`) for the compositor's lifetime. Returns a
/// guard whose `Drop` restores the original stderr. `None` (no redirect) if
/// any step fails — never blocks startup.
pub fn redirect_stderr_to_logfile(
    log_dir: &std::path::Path,
    configured: bool,
) -> Option<StderrGuard> {
    redirect_stderr_to(open_stderr_logfile(log_dir, configured)?)
}

/// The stderr capture file, opened for append in `log_dir` — the same path
/// startup rotation and `doctor` use, so the configured cap applies to it.
fn open_stderr_logfile(log_dir: &std::path::Path, configured: bool) -> Option<std::fs::File> {
    let default_log_dir = thegn_core::util::xdg_state_home().join("thegn/logs");
    open_stderr_logfile_with_default(log_dir, &default_log_dir, configured)
}

fn open_stderr_logfile_with_default(
    log_dir: &std::path::Path,
    default_log_dir: &std::path::Path,
    configured: bool,
) -> Option<std::fs::File> {
    ensure_stderr_log_dir(log_dir, default_log_dir, configured).ok()?;
    let path = log_dir.join("thegn-stderr.log");
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_NOFOLLOW)
            .open(path)
            .ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || !thegn_core::fsperm::owned_by_current_user(&metadata) {
            return None;
        }
        if metadata.permissions().mode() & 0o7777 != 0o600 {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .ok()?;
        }
        Some(file)
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .ok()?;
        let metadata = file.metadata().ok()?;
        (metadata.is_file() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
            .then_some(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok()?;
        file.metadata().ok()?.is_file().then_some(file)
    }
}

fn ensure_stderr_log_dir(
    log_dir: &std::path::Path,
    default_log_dir: &std::path::Path,
    configured: bool,
) -> std::io::Result<()> {
    if !configured {
        let anchor = default_log_dir
            .parent()
            .and_then(std::path::Path::parent)
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "default log directory has no state root",
                )
            })?;
        thegn_core::fsperm::ensure_private_dir_beneath(anchor, std::path::Path::new("thegn/logs"))?;
        Ok(())
    } else {
        std::fs::create_dir_all(log_dir)
    }
}

/// Whether a cached state file is restricted to its owner. Unix checks the
/// mode bits; Windows has no portable Unix-mode equivalent and relies on the
/// per-user state directory ACL.
pub fn is_owner_only(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|meta| meta.permissions().mode() & 0o077 == 0)
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        let _ = path;
        true
    }
}

/// Tighten a cache file's permissions after an atomic temporary write. Unix
/// uses `0600`; Windows relies on the per-user state directory ACL.
pub fn restrict_file_owner_only(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(windows)]
    {
        let _ = path;
    }
}

/// Stub for targets without Unix signals or a Windows console handler.
#[cfg(not(any(unix, windows)))]
pub struct InterruptGuard;

#[cfg(not(any(unix, windows)))]
impl InterruptGuard {
    pub fn install() -> Self {
        Self
    }
    pub fn fired(&self) -> bool {
        false
    }
    /// No handler is installed here, so nothing is ever counted.
    pub fn count(&self) -> u32 {
        0
    }
    /// A flag that is never set: no handler is installed here.
    pub fn flag(&self) -> &'static std::sync::atomic::AtomicBool {
        static NEVER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        &NEVER
    }
}

#[cfg(test)]
mod stderr_log_tests {
    /// Regression: the stderr capture used to hard-code
    /// `$XDG_STATE_HOME/thegn/logs`, so with `[log] dir` / `THEGN_LOG_DIR` set
    /// the startup rotation and `doctor` looked at a file that was never
    /// written and the real capture grew without its cap.
    #[test]
    fn stderr_capture_lands_in_the_configured_log_dir() {
        let root = tempfile::tempdir().unwrap();
        let mut cfg = thegn_core::config::Config::default();
        cfg.log.dir = root.path().join("custom-logs").display().to_string();
        let log_dir = cfg.log.dir_path();
        assert!(super::open_stderr_logfile(&log_dir, true).is_some());
        let sink = crate::cmd::doctor::log_sinks(&cfg)
            .into_iter()
            .find(|sink| sink.name == "thegn-stderr.log")
            .unwrap();
        assert_eq!(sink.path, log_dir.join("thegn-stderr.log"));
        assert!(sink.path.is_file(), "doctor's stderr sink was not created");
    }
}

#[cfg(all(test, unix))]
mod stderr_log_destination_tests {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn stderr_default_directory_and_log_are_owner_only() {
        let root = tempfile::tempdir().expect("temporary log root");
        let log_dir = root.path().join("state/thegn/logs");
        std::fs::create_dir_all(root.path().join("state")).expect("create state root");
        let file = super::open_stderr_logfile_with_default(&log_dir, &log_dir, false)
            .expect("open stderr log");
        drop(file);
        assert_eq!(
            std::fs::metadata(&log_dir)
                .expect("dir metadata")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(log_dir.join("thegn-stderr.log"))
                .expect("stderr log metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn stderr_configured_parent_mode_is_preserved_and_file_is_private() {
        let root = tempfile::tempdir().expect("temporary log root");
        let log_dir = root.path().join("shared-logs");
        std::fs::create_dir(&log_dir).expect("create configured log directory");
        std::fs::set_permissions(&log_dir, std::fs::Permissions::from_mode(0o755))
            .expect("set shared parent mode");
        let file = super::open_stderr_logfile(&log_dir, true).expect("open configured stderr log");
        drop(file);
        assert_eq!(
            std::fs::metadata(&log_dir)
                .expect("parent metadata")
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(
            std::fs::metadata(log_dir.join("thegn-stderr.log"))
                .expect("stderr log metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn explicit_default_destination_keeps_its_parent_mode() {
        let root = tempfile::tempdir().expect("temporary log root");
        let log_dir = root.path().join("logs");
        std::fs::create_dir(&log_dir).expect("create configured log directory");
        std::fs::set_permissions(&log_dir, std::fs::Permissions::from_mode(0o755))
            .expect("set shared parent mode");
        super::ensure_stderr_log_dir(&log_dir, &log_dir, true)
            .expect("preserve explicit default destination");
        assert_eq!(
            std::fs::metadata(&log_dir).unwrap().permissions().mode() & 0o777,
            0o755
        );
    }

    #[test]
    fn stderr_reopen_tightens_loose_file_and_retains_records() {
        let root = tempfile::tempdir().expect("temporary log root");
        let log_dir = root.path().join("logs");
        std::fs::create_dir(&log_dir).expect("create log directory");
        let path = log_dir.join("thegn-stderr.log");
        std::fs::write(&path, b"prior stderr record\n").expect("write prior record");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .expect("make stderr file loose");
        let mut file = super::open_stderr_logfile(&log_dir, true).expect("reopen stderr log");
        use std::io::Write;
        writeln!(file, "new stderr record").expect("append stderr record");
        drop(file);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let records = std::fs::read_to_string(&path).unwrap();
        assert!(records.contains("prior stderr record"), "{records}");
        assert!(records.contains("new stderr record"), "{records}");
    }

    #[test]
    fn startup_rotation_secures_loose_stderr_generation_and_replacement() {
        let root = tempfile::tempdir().expect("temporary log root");
        let log_dir = root.path().join("logs");
        std::fs::create_dir(&log_dir).expect("create log directory");
        let active = log_dir.join("thegn-stderr.log");
        std::fs::write(&active, vec![b'x'; 2 * 1024 * 1024]).expect("create oversized log");
        std::fs::set_permissions(&active, std::fs::Permissions::from_mode(0o644))
            .expect("make fixture loose");

        thegn_core::log_trace::rotate_if_over(&active, 1);
        let replacement = super::open_stderr_logfile(&log_dir, true).expect("open replacement log");
        drop(replacement);

        for path in [active, log_dir.join("thegn-stderr.log.1")] {
            assert_eq!(
                std::fs::metadata(&path)
                    .expect("generation metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        assert_eq!(
            std::fs::metadata(log_dir.join("thegn-stderr.log.1"))
                .expect("rotated stderr metadata")
                .len(),
            2 * 1024 * 1024
        );
    }

    #[test]
    fn stderr_capture_refuses_a_symlink_destination() {
        let root = tempfile::tempdir().expect("temporary log root");
        let target = root.path().join("outside.log");
        std::fs::write(&target, b"sentinel").expect("create symlink target");
        let log_dir = root.path().join("logs");
        std::fs::create_dir_all(&log_dir).expect("create log directory");
        std::os::unix::fs::symlink(&target, log_dir.join("thegn-stderr.log"))
            .expect("create log symlink");

        assert!(super::open_stderr_logfile(&log_dir, true).is_none());
        assert_eq!(
            std::fs::read(target).expect("read symlink target"),
            b"sentinel"
        );
    }

    #[test]
    fn stderr_capture_refuses_a_fifo_without_blocking() {
        let root = tempfile::tempdir().expect("temporary log root");
        let log_dir = root.path().join("logs");
        std::fs::create_dir_all(&log_dir).expect("create log directory");
        let fifo = log_dir.join("thegn-stderr.log");
        let fifo_c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).expect("FIFO path");
        // SAFETY: `fifo_c` is a valid NUL-terminated path and mkfifo does not retain it.
        let result = unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) };
        assert_eq!(result, 0, "create log FIFO");

        assert!(super::open_stderr_logfile(&log_dir, true).is_none());
    }
}

#[cfg(test)]
mod state_file_tests {
    use super::{remove_state_file, test_symlink, test_symlink_supported, write_state_file};
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn owner_only(path: &std::path::Path, want: u32) -> bool {
        // `None` on platforms without mode bits (Windows uses a DACL).
        thegn_core::fsperm::mode_bits(path)
            .unwrap()
            .is_none_or(|mode| mode == want)
    }

    #[test]
    fn write_state_file_publishes_an_owner_only_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("drawer/state");
        write_state_file(&path, "tool:db");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "tool:db");
        assert!(owner_only(&path, 0o600));
        assert!(owner_only(path.parent().unwrap(), 0o700));
    }

    #[test]
    fn write_state_file_tightens_an_existing_loose_parent() {
        let dir = tempfile::tempdir().unwrap();
        let loose = dir.path().join("loose");
        std::fs::create_dir(&loose).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = loose.join("state");
        write_state_file(&path, "v");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "v");
        assert!(owner_only(&loose, 0o700));
    }

    #[test]
    fn write_state_file_logs_unanchored_path_refusals() {
        let capture = Capture::default();
        let writer = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            write_state_file(std::path::Path::new("state"), "v");
            write_state_file(std::path::Path::new(""), "v");
        });

        let log = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("state file parent has no trusted anchor"));
        assert!(log.contains("state file has no parent directory"));
    }

    /// Regression guard for symlinked-leaf refusal, not the removed
    /// ensure-then-open race.
    #[test]
    fn write_state_file_refuses_a_symlinked_parent_directory() {
        if !test_symlink_supported() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let leaf = dir.path().join("leaf");
        std::fs::create_dir(&target).unwrap();
        test_symlink(&target, &leaf).unwrap();

        write_state_file(&leaf.join("state"), "must-not-escape");

        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 0);
    }

    #[test]
    fn remove_state_file_deletes_the_entry_and_refuses_a_symlinked_parent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("drawer/state");
        write_state_file(&path, "tool:db");
        remove_state_file(&path);
        assert!(!path.exists());
        remove_state_file(&path); // already absent: a no-op

        if !test_symlink_supported() {
            return;
        }
        let target = dir.path().join("target");
        let leaf = dir.path().join("leaf");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("state"), "keep-me").unwrap();
        test_symlink(&target, &leaf).unwrap();
        remove_state_file(&leaf.join("state"));
        assert_eq!(
            std::fs::read_to_string(target.join("state")).unwrap(),
            "keep-me"
        );
    }

    #[test]
    fn remove_state_file_repairs_a_non_writable_owner_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("drawer/state");
        write_state_file(&path, "tool:db");
        assert!(path.exists());
        let parent = path.parent().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o500)).unwrap();
        }

        remove_state_file(&path);

        assert!(!path.exists());
        assert!(owner_only(parent, 0o700));
    }

    #[test]
    fn write_state_file_replaces_a_symlinked_final_entry_without_following_it() {
        // Positive control: this behaviour held before the owner-only rewrite.
        if !test_symlink_supported() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "keep-me").unwrap();
        let state = dir.path().join("state");
        test_symlink(&victim, &state).unwrap();
        write_state_file(&state, "v");
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep-me");
        assert_eq!(std::fs::read_to_string(&state).unwrap(), "v");
        assert!(
            !std::fs::symlink_metadata(&state)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn write_state_file_leaves_no_temporary_beside_the_state() {
        // Positive control: the atomic publish must not strand its temp file.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/state");
        write_state_file(&path, "one");
        write_state_file(&path, "two");
        let names: Vec<String> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["state".to_string()]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
    }
}
