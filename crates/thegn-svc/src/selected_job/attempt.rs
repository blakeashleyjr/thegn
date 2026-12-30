//! The attempt vocabulary the selected-job executors share: an attempt's
//! lifecycle and cleanup states, the owner lease a running attempt keeps in its
//! row, and the ledger file names.

use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Lifecycle of one reserved attempt.
///
/// The record is written before every step that can reach the provider, so an
/// interrupted run is never rerun blindly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AttemptState {
    /// Slot and envelope reserved; nothing was sent.
    Reserved,
    /// A dispatch request may exist; its outcome is unknown until the provider
    /// acknowledges a session.
    Dispatching,
    /// The provider acknowledged a session; `session` names it.
    Running,
    /// A terminal exit was observed.
    Finished,
    /// The recipe's process was terminated by a signal (`signal`).
    Signalled,
    /// The runner stopped the recipe at the submitted deadline.
    TimedOut,
    /// Cancelled at our request.
    Cancelled,
    /// The stream ended without a terminal exit, or the dispatch outcome is
    /// unknown. The command may have run.
    Indeterminate,
    /// Closed before any command could have run: the transfer failed, or the
    /// provider definitively rejected the exec upgrade (an HTTP 4xx). This is
    /// the only state that proves "never ran".
    Rejected,
}

/// Cleanup state of the command tree an attempt left behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Cleanup {
    /// The command ended by itself (or never ran); nothing is outstanding.
    NotNeeded,
    /// The tree may still be running; a reconciler confirms it.
    Pending,
    /// Confirmed gone
    /// ([`AttemptStore::mark_cleaned`](super::ledger::AttemptStore::mark_cleaned),
    /// or a confirmed kill).
    Done,
}

/// How often a live owner refreshes its lease heartbeat. Recovery treats a
/// heartbeat younger than twice this as proof of a live owner.
pub(crate) const LEASE_HEARTBEAT: Duration = Duration::from_secs(15);

/// How far ahead of the reader's clock a heartbeat may sit and still count as
/// fresh.
const LEASE_CLOCK_SKEW_MS: i64 = 5_000;

/// The ownership lease a running attempt keeps in its non-terminal row, shared
/// by the Sprites and Vercel executors.
///
/// Recovery treats a row as owned and live, and skips it whatever its age, when
/// either the heartbeat is fresh or (Linux only) the recorded process still
/// exists in the same boot with the same start time. A host suspended past the
/// staleness margin therefore no longer makes a live run look stale: after the
/// resume the pid is still there. A row with no lease (an older record) keeps
/// the age-only staleness rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OwnerLease {
    /// The owning process.
    pub pid: u32,
    /// `/proc/sys/kernel/random/boot_id` at the time the lease was taken; `None`
    /// where the platform has none (pid checks are then skipped).
    pub boot_id: Option<String>,
    /// The owner's process start time (`/proc/<pid>/stat` field 22), so a
    /// recycled pid is not mistaken for the owner.
    pub start_ticks: Option<u64>,
    pub started_at_ms: i64,
    /// Refreshed every `LEASE_HEARTBEAT` by the owner, by compare-and-swap.
    pub heartbeat_ms: i64,
}

/// What `/proc/<pid>/stat` says about a process.
struct ProcStat {
    zombie: bool,
    start_ticks: u64,
}

/// Parse `/proc/<pid>/stat`; `None` off Linux or when the process is gone. The
/// `comm` field may hold spaces and parentheses, so fields are read after the
/// last `)`.
fn proc_stat(pid: u32) -> Option<ProcStat> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?;
    // Field 3 was the state; field 22 (start time) is the 19th after it.
    let start_ticks = fields.nth(18)?.parse().ok()?;
    Some(ProcStat {
        zombie: state.starts_with('Z'),
        start_ticks,
    })
}

/// This boot's id (Linux), read once; `None` elsewhere.
fn boot_id() -> Option<String> {
    static BOOT_ID: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    BOOT_ID
        .get_or_init(|| {
            if !cfg!(target_os = "linux") {
                return None;
            }
            std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
                .ok()
                .map(|text| text.trim().to_owned())
                .filter(|text| !text.is_empty())
        })
        .clone()
}

impl OwnerLease {
    /// A lease for this process, heartbeat now.
    pub fn current(now_ms: i64) -> Self {
        let pid = std::process::id();
        Self {
            pid,
            boot_id: boot_id(),
            start_ticks: proc_stat(pid).map(|stat| stat.start_ticks),
            started_at_ms: now_ms,
            heartbeat_ms: now_ms,
        }
    }

    /// The same lease with its heartbeat moved to `now_ms`.
    #[must_use]
    pub fn refreshed(&self, now_ms: i64) -> Self {
        Self {
            heartbeat_ms: now_ms,
            ..self.clone()
        }
    }

    /// True while the owner can still be driving the attempt: a fresh heartbeat,
    /// or the same process (same boot, same start time, not a zombie) is alive.
    pub fn is_live(&self, now_ms: i64) -> bool {
        let window = millis_i64(LEASE_HEARTBEAT * 2);
        // A heartbeat a little in the future is clock skew; one far in the future
        // is a wrong clock or a corrupt row and proves nothing.
        let age = now_ms.saturating_sub(self.heartbeat_ms);
        if (-LEASE_CLOCK_SKEW_MS..=window).contains(&age) {
            return true;
        }
        let Some(recorded) = self.boot_id.as_deref() else {
            return false;
        };
        if boot_id().as_deref() != Some(recorded) {
            return false;
        }
        proc_stat(self.pid).is_some_and(|stat| {
            !stat.zombie
                && self
                    .start_ticks
                    .is_none_or(|ticks| ticks == stat.start_ticks)
        })
    }
}

pub(crate) fn state_name(state: AttemptState) -> &'static str {
    match state {
        AttemptState::Reserved => "reserved",
        AttemptState::Dispatching => "dispatching",
        AttemptState::Running => "running",
        AttemptState::Finished => "finished",
        AttemptState::Signalled => "signalled",
        AttemptState::TimedOut => "timed-out",
        AttemptState::Cancelled => "cancelled",
        AttemptState::Indeterminate => "indeterminate",
        AttemptState::Rejected => "rejected",
    }
}

pub(crate) fn attempt_file(attempt: u64) -> String {
    format!("attempt-{attempt:010}.json")
}

pub(crate) fn attempt_from_file(name: &str) -> Option<u64> {
    name.strip_prefix("attempt-")?
        .strip_suffix(".json")?
        .parse()
        .ok()
}

pub(crate) fn millis_i64(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}
