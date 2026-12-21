//! Resident-process ownership seam. All OS-specific lifecycle code stays here.
//! Unix groups and Windows direct-child handles do not certify escaped trees.
//! On Linux, termination also kills the live leader's tracked descendants,
//! including setsid children; descendants re-parented before termination are not reached.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::*;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::*;

/// A termination request that reached the leader. A group signal failure
/// (Unix) stays separate because the leader must still be waited for and reaped.
#[derive(Debug, Default)]
pub(crate) struct Terminated {
    pub group_error: Option<std::io::Error>,
}

pub(crate) fn is_windows() -> bool {
    cfg!(windows)
}

/// Whether a child process ended from the platform's Ctrl-C signal.
pub(crate) fn exit_was_sigint(status: &std::process::ExitStatus) -> bool {
    platform_exit_was_sigint(status)
}

/// A Linux-only resident descendant refresh timer. Other platforms leave the
/// refresh branch pending because their process tracking follows platform
/// policy.
pub(crate) fn resident_refresh_timer() -> Option<tokio::time::Interval> {
    #[cfg(target_os = "linux")]
    {
        let mut timer = tokio::time::interval_at(
            tokio::time::Instant::now() + ESCAPEE_REFRESH_INTERVAL,
            ESCAPEE_REFRESH_INTERVAL,
        );
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        Some(timer)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Refresh Linux descendant identities when the resident timer fires.
pub(crate) fn refresh_descendants(_leader: &mut Leader) {
    #[cfg(target_os = "linux")]
    _leader.refresh_descendants();
}

/// Clean up Linux-tracked descendants. Other platforms complete this step
/// immediately and continue through their native process-group cleanup.
pub(crate) async fn cleanup_descendants(
    _leader: &mut Leader,
    _deadline: tokio::time::Instant,
) -> bool {
    #[cfg(target_os = "linux")]
    {
        _leader.kill_tracked_descendants();
        _leader.wait_descendants_until(_deadline).await
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

/// Whether metadata describes a file the current platform can execute.
/// Unix checks execute mode bits; Windows applies its normal process lookup
/// rules after regular-file validation.
pub(crate) fn is_executable_file(metadata: &std::fs::Metadata) -> bool {
    platform_is_executable_file(metadata)
}

/// Whether a file copied into a Sprites snapshot should carry the executable
/// bit on the Linux sprite. Unix keeps the file's own mode bits. Windows has
/// none, and its spawn lookup treats every regular file as runnable, so it
/// marks only files whose content says they run: a shebang or an ELF header.
pub(crate) fn snapshot_file_is_executable(metadata: &std::fs::Metadata, contents: &[u8]) -> bool {
    platform_snapshot_file_is_executable(metadata, contents)
}

/// Content heuristic for a file that runs on a Unix host: a `#!` script or an
/// ELF binary. Used where the source filesystem has no mode bits.
#[cfg_attr(unix, allow(dead_code))]
pub(crate) fn content_looks_executable(contents: &[u8]) -> bool {
    contents.starts_with(b"#!") || contents.starts_with(b"\x7fELF")
}

/// Refuse executables that can be replaced by an unrelated local user.
pub(crate) fn executable_trust(metadata: &std::fs::Metadata) -> Result<(), String> {
    platform_executable_trust(metadata)
}

/// Platform-specific executable identity fields (Unix uid/mode, absent on Windows).
pub(crate) fn executable_identity_metadata(
    metadata: &std::fs::Metadata,
) -> (Option<u32>, Option<u32>) {
    platform_executable_identity_metadata(metadata)
}

/// Filesystem identity fields used to bind a verified voice-model marker to
/// the exact file that was hashed. Platforms without these fields return None.
pub(crate) fn voice_model_identity_metadata(
    metadata: &std::fs::Metadata,
) -> (Option<u64>, Option<u64>, Option<i64>, Option<i64>) {
    platform_voice_model_identity_metadata(metadata)
}

/// Whether an accept error is a platform-specific resource exhaustion error.
pub(crate) fn is_transient_accept_resource_error(raw_os_error: Option<i32>) -> bool {
    platform_is_transient_accept_resource_error(raw_os_error)
}

#[cfg(test)]
pub(crate) fn accept_resource_error_for_test() -> std::io::Error {
    platform_accept_resource_error_for_test()
}

#[cfg(test)]
pub(crate) fn set_mode_for_test(path: &std::path::Path, mode: u32) -> std::io::Result<()> {
    platform_set_mode_for_test(path, mode)
}

#[cfg(test)]
pub(crate) fn non_utf8_path_for_test(parent: &std::path::Path) -> Option<std::path::PathBuf> {
    platform_non_utf8_path_for_test(parent)
}

#[cfg(test)]
mod native_tests;
