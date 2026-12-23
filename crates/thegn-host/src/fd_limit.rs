//! Raise the process open-file-descriptor limit at startup.
//!
//! thegn is its own terminal multiplexer: every pane is a PTY (one master fd) +
//! a reader thread + a child process, and parked-but-resident workspaces keep
//! their panes alive so switching is instant. A long session across many
//! workspaces and terminals therefore holds a lot of fds at once. Under the
//! default soft `RLIMIT_NOFILE` (often 1024) the process can exhaust its fds,
//! at which point *every* git read fails at once — `gix::discover` can't open
//! `.git` and CLI-fallback subprocesses can't spawn — and the panel header
//! collapses to a bare "—". `[workspace].pool_limit` bounds the accumulation;
//! this raises the ceiling so the common case never gets close.
//!
//! Standard practice for terminal multiplexers (tmux, zellij do the same): lift
//! the soft limit to the hard limit, which needs no privilege. Best-effort — a
//! failure never blocks startup; it just leaves the inherited limit in place.

/// Raise the soft `RLIMIT_NOFILE` to the hard limit. Returns the resolved
/// `(soft, hard)` after the attempt, for logging. Best-effort and idempotent:
/// a no-op when the soft limit already equals the hard limit.
#[cfg(unix)]
pub(crate) fn raise_fd_limit() -> Option<(u64, u64)> {
    // SAFETY: `getrlimit`/`setrlimit` on RLIMIT_NOFILE with a valid, stack-owned
    // `rlimit` are standard POSIX calls with no aliasing or lifetime hazards.
    unsafe {
        let mut lim = std::mem::zeroed::<libc::rlimit>();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) != 0 {
            return None;
        }
        let soft = raise_soft_limit(lim.rlim_cur as u64, lim.rlim_max as u64, |cur, max| {
            let want = libc::rlimit {
                rlim_cur: cur as libc::rlim_t,
                rlim_max: max as libc::rlim_t,
            };
            libc::setrlimit(libc::RLIMIT_NOFILE, &want) == 0
        });
        lim.rlim_cur = soft as libc::rlim_t;
        Some((soft, lim.rlim_max as u64))
    }
}

/// Raise logic over an injected `setrlimit`: try the hard limit, then retry
/// capped at `FALLBACK_SOFT_CAP` when that is refused (macOS refuses a soft
/// limit above `OPEN_MAX`, including an unlimited hard limit). Returns the
/// resulting soft limit; a refused retry keeps the inherited soft limit.
#[cfg(unix)]
fn raise_soft_limit(soft: u64, hard: u64, mut setrlimit: impl FnMut(u64, u64) -> bool) -> u64 {
    if soft >= hard {
        return soft;
    }
    if setrlimit(hard, hard) {
        return hard;
    }
    if let Some(capped) = fallback_soft_limit(soft, hard)
        && setrlimit(capped, hard)
    {
        return capped;
    }
    soft
}

/// Darwin's `OPEN_MAX`: `setrlimit(RLIMIT_NOFILE)` there rejects a soft limit
/// above it (EINVAL), so a hard limit of `RLIM_INFINITY` cannot be adopted as is.
#[cfg(unix)]
const FALLBACK_SOFT_CAP: u64 = 10_240;

/// The soft limit to retry with when raising straight to the hard limit was
/// refused: the hard limit capped at [`FALLBACK_SOFT_CAP`], or `None` when that
/// would not raise the current soft limit.
#[cfg(unix)]
fn fallback_soft_limit(soft: u64, hard: u64) -> Option<u64> {
    let capped = hard.min(FALLBACK_SOFT_CAP);
    (capped > soft).then_some(capped)
}

/// Non-unix platforms have no `RLIMIT_NOFILE`; nothing to raise.
#[cfg(not(unix))]
pub(crate) fn raise_fd_limit() -> Option<(u64, u64)> {
    None
}

/// The current `(soft, hard)` `RLIMIT_NOFILE`, without changing it.
///
/// For `thegn doctor`: the startup raise is logged once at `THEGN_LOG=info` and
/// then invisible, but the number matters most in the launch a user can't see —
/// a Dock/Spotlight `.app` start inherits launchd's environment, not the shell's,
/// so the ceiling there is not the one `ulimit -n` reports. `(0, 0)` off unix,
/// where the concept doesn't exist.
pub(crate) fn current() -> (u64, u64) {
    #[cfg(unix)]
    {
        // SAFETY: `getrlimit` on RLIMIT_NOFILE with a stack-owned `rlimit`.
        unsafe {
            let mut lim = std::mem::zeroed::<libc::rlimit>();
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) != 0 {
                return (0, 0);
            }
            (lim.rlim_cur as u64, lim.rlim_max as u64)
        }
    }
    #[cfg(not(unix))]
    {
        (0, 0)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Regression: on macOS a hard limit of `RLIM_INFINITY` made the single
    /// raise attempt fail, leaving the inherited soft limit (often 256).
    #[test]
    fn refused_raise_retries_at_the_open_max_cap() {
        let infinity: u64 = libc::RLIM_INFINITY;
        assert_eq!(fallback_soft_limit(256, infinity), Some(FALLBACK_SOFT_CAP));
        assert_eq!(fallback_soft_limit(256, 4096), Some(4096));
        // Never a lowering or a no-op retry.
        assert_eq!(fallback_soft_limit(FALLBACK_SOFT_CAP, infinity), None);
        assert_eq!(fallback_soft_limit(20_000, infinity), None);

        // The raise itself: the first attempt at the hard limit is refused,
        // the capped retry is accepted, and both attempted limits are visible.
        let mut attempts = Vec::new();
        let soft = raise_soft_limit(256, infinity, |cur, max| {
            attempts.push((cur, max));
            attempts.len() == 2
        });
        assert_eq!(soft, FALLBACK_SOFT_CAP);
        assert_eq!(
            attempts,
            vec![(infinity, infinity), (FALLBACK_SOFT_CAP, infinity)]
        );

        // A refused retry leaves the inherited soft limit in force.
        let soft = raise_soft_limit(256, infinity, |_, _| false);
        assert_eq!(soft, 256);

        // A direct raise to a finite hard limit succeeds without a retry.
        let mut attempts = Vec::new();
        let soft = raise_soft_limit(256, 4096, |cur, max| {
            attempts.push((cur, max));
            true
        });
        assert_eq!(soft, 4096);
        assert_eq!(attempts, vec![(4096, 4096)]);
    }

    #[test]
    fn soft_limit_ends_at_or_above_the_original() {
        // Capture the inherited soft limit, then raise. The post-raise soft
        // limit must never be *below* where we started (it climbs to the hard
        // limit, or stays put when already there).
        let before = unsafe {
            let mut lim = std::mem::zeroed::<libc::rlimit>();
            assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim), 0);
            lim.rlim_cur as u64
        };
        let (soft, hard) = raise_fd_limit().expect("getrlimit succeeds on unix");
        assert!(
            soft >= before,
            "soft {soft} dropped below original {before}"
        );
        assert!(soft <= hard, "soft {soft} exceeds hard {hard}");
    }
}
