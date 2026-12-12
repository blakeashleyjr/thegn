//! Builder status: the pure state machine and the `schema 1` JSON snapshot
//! for the ssh builders thegn polls.
//!
//! Each poll runs the headroom probe and reads the job queue through the
//! builder's existing ControlMaster (`thegn-svc`). This module owns what the
//! poll result means: a heartbeat that goes **stale** after 15 s without a
//! successful poll and is **down** after 60 s. It performs no I/O and no
//! polling itself, so the poller can live off the host event loop.
//!
//! Clock: a heartbeat age is the observer's monotonic time since its last
//! successful poll. Only differences on that one clock are compared, so the
//! builder's wall clock (which may be skewed or wrong) never enters the state.
//!
//! The snapshot ([`BuilderSnapshot`]) is schema version [`SNAPSHOT_SCHEMA`].
//! A builder that was never polled successfully is `unknown`, not `down`.

use serde::Serialize;

use crate::host_probe::{Headroom, JobCounts};

/// Snapshot JSON schema version. Bump it on any incompatible field change.
pub const SNAPSHOT_SCHEMA: u32 = 1;

/// A heartbeat older than this is `stale` (strictly greater than).
pub const STALE_AFTER_MS: u64 = 15_000;

/// A heartbeat older than this is `down` (strictly greater than).
pub const DOWN_AFTER_MS: u64 = 60_000;

/// What a builder's heartbeat says about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BuilderState {
    /// No successful poll yet, so there is no heartbeat to age.
    Unknown,
    /// Last successful poll is at most [`STALE_AFTER_MS`] old.
    Up,
    /// Last successful poll is older than [`STALE_AFTER_MS`].
    Stale,
    /// Last successful poll is older than [`DOWN_AFTER_MS`].
    Down,
}

/// The state for a heartbeat of the given age (`None` = never polled).
pub fn state_at(heartbeat_age_ms: Option<u64>) -> BuilderState {
    match heartbeat_age_ms {
        None => BuilderState::Unknown,
        Some(age) if age > DOWN_AFTER_MS => BuilderState::Down,
        Some(age) if age > STALE_AFTER_MS => BuilderState::Stale,
        Some(_) => BuilderState::Up,
    }
}

/// One builder's poll history: its heartbeat and the last sample it answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuilderTrack {
    env: String,
    host: String,
    last_ok_ms: Option<u64>,
    last: Option<(Headroom, JobCounts)>,
}

impl BuilderTrack {
    /// A builder that has not answered a poll yet.
    pub fn new(env: impl Into<String>, host: impl Into<String>) -> Self {
        Self {
            env: env.into(),
            host: host.into(),
            last_ok_ms: None,
            last: None,
        }
    }

    /// A poll answered at `now_ms`: the heartbeat resets and the sample
    /// replaces the previous one. A failed poll is simply not recorded, so
    /// the heartbeat keeps aging.
    pub fn record_ok(&mut self, now_ms: u64, headroom: Headroom, jobs: JobCounts) {
        self.last_ok_ms = Some(now_ms);
        self.last = Some((headroom, jobs));
    }

    /// Milliseconds since the last successful poll, or `None` if there was none.
    pub fn heartbeat_age_ms(&self, now_ms: u64) -> Option<u64> {
        self.last_ok_ms.map(|t| now_ms.saturating_sub(t))
    }

    /// The builder's state at `now_ms`.
    pub fn state(&self, now_ms: u64) -> BuilderState {
        state_at(self.heartbeat_age_ms(now_ms))
    }

    fn row(&self, now_ms: u64) -> BuilderRow {
        BuilderRow {
            env: self.env.clone(),
            host: self.host.clone(),
            state: self.state(now_ms),
            heartbeat_age_ms: self.heartbeat_age_ms(now_ms),
            headroom: self.last.map(|(h, _)| h),
            jobs: self.last.map(|(_, j)| j),
        }
    }
}

/// One builder in the snapshot. `headroom` and `jobs` are the last successful
/// sample, kept even when the state is stale or down, so the reader can see
/// what the builder looked like when it was last heard from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BuilderRow {
    pub env: String,
    pub host: String,
    pub state: BuilderState,
    pub heartbeat_age_ms: Option<u64>,
    pub headroom: Option<Headroom>,
    pub jobs: Option<JobCounts>,
}

/// The builder status snapshot, schema version [`SNAPSHOT_SCHEMA`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BuilderSnapshot {
    pub schema: u32,
    pub builders: Vec<BuilderRow>,
}

impl BuilderSnapshot {
    /// The snapshot as one line of JSON.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }
}

/// The snapshot of every tracked builder at `now_ms`, in the order given.
pub fn snapshot(now_ms: u64, tracks: &[BuilderTrack]) -> BuilderSnapshot {
    BuilderSnapshot {
        schema: SNAPSHOT_SCHEMA,
        builders: tracks.iter().map(|t| t.row(now_ms)).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headroom() -> Headroom {
        Headroom {
            cpus: 8,
            mem_total_kb: 32_768_000,
            mem_available_kb: 16_384_000,
            load1_milli: 2500,
            load1_available: true,
            disk_free_bytes: 1,
            containers_running: 0,
        }
    }

    fn jobs() -> JobCounts {
        JobCounts {
            running: 1,
            queued: 2,
        }
    }

    #[test]
    fn thresholds_are_strictly_greater_than() {
        assert_eq!(state_at(None), BuilderState::Unknown);
        assert_eq!(state_at(Some(0)), BuilderState::Up);
        assert_eq!(state_at(Some(STALE_AFTER_MS)), BuilderState::Up);
        assert_eq!(state_at(Some(STALE_AFTER_MS + 1)), BuilderState::Stale);
        assert_eq!(state_at(Some(DOWN_AFTER_MS)), BuilderState::Stale);
        assert_eq!(state_at(Some(DOWN_AFTER_MS + 1)), BuilderState::Down);
    }

    #[test]
    fn never_polled_is_unknown_then_up_after_first_ok() {
        let mut t = BuilderTrack::new("ssh", "builder-1");
        assert_eq!(t.state(1_000), BuilderState::Unknown);
        t.record_ok(1_000, headroom(), jobs());
        assert_eq!(t.state(1_000), BuilderState::Up);
    }

    #[test]
    fn heartbeat_ages_stale_then_down_without_polls() {
        let mut t = BuilderTrack::new("ssh", "h");
        t.record_ok(10_000, headroom(), jobs());
        assert_eq!(t.state(10_000 + STALE_AFTER_MS), BuilderState::Up);
        assert_eq!(t.state(10_000 + STALE_AFTER_MS + 1), BuilderState::Stale);
        assert_eq!(t.state(10_000 + DOWN_AFTER_MS + 1), BuilderState::Down);
    }

    #[test]
    fn a_later_ok_poll_recovers_a_down_builder() {
        let mut t = BuilderTrack::new("ssh", "h");
        t.record_ok(0, headroom(), jobs());
        assert_eq!(t.state(DOWN_AFTER_MS + 5), BuilderState::Down);
        t.record_ok(DOWN_AFTER_MS + 5, headroom(), jobs());
        assert_eq!(t.state(DOWN_AFTER_MS + 5), BuilderState::Up);
    }

    #[test]
    fn clock_never_runs_backwards_into_negative_age() {
        let mut t = BuilderTrack::new("ssh", "h");
        t.record_ok(500, headroom(), jobs());
        assert_eq!(t.heartbeat_age_ms(100), Some(0));
    }

    #[test]
    fn snapshot_without_samples_is_unknown_with_nulls() {
        let snap = snapshot(0, &[BuilderTrack::new("ssh", "h")]);
        assert_eq!(snap.schema, 1);
        assert_eq!(
            snap.to_json().unwrap(),
            r#"{"schema":1,"builders":[{"env":"ssh","host":"h","state":"unknown","heartbeat_age_ms":null,"headroom":null,"jobs":null}]}"#
        );
    }

    #[test]
    fn snapshot_keeps_last_sample_when_down() {
        let mut t = BuilderTrack::new("ssh", "h");
        t.record_ok(0, headroom(), jobs());
        let snap = snapshot(DOWN_AFTER_MS + 1, &[t]);
        let row = &snap.builders[0];
        assert_eq!(row.state, BuilderState::Down);
        assert_eq!(row.heartbeat_age_ms, Some(DOWN_AFTER_MS + 1));
        assert_eq!(row.jobs, Some(jobs()));
        assert_eq!(row.headroom, Some(headroom()));
        let json = snap.to_json().unwrap();
        assert!(json.contains(r#""state":"down""#), "{json}");
        assert!(
            json.contains(r#""jobs":{"running":1,"queued":2}"#),
            "{json}"
        );
    }

    #[test]
    fn snapshot_preserves_builder_order() {
        let a = BuilderTrack::new("a", "ha");
        let b = BuilderTrack::new("b", "hb");
        let snap = snapshot(0, &[b, a]);
        let envs: Vec<&str> = snap.builders.iter().map(|r| r.env.as_str()).collect();
        assert_eq!(envs, ["b", "a"]);
    }
}
