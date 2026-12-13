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

use std::collections::BTreeMap;
use std::str::FromStr;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::builder_image::BuilderImageTarget;
use crate::host_probe::{Headroom, JobCounts};

/// Snapshot JSON schema version. Bump it on any incompatible field change.
pub const SNAPSHOT_SCHEMA: u32 = 1;

/// A heartbeat older than this is `stale` (strictly greater than).
pub const STALE_AFTER_MS: u64 = 15_000;

/// A heartbeat older than this is `down` (strictly greater than).
pub const DOWN_AFTER_MS: u64 = 60_000;

/// The derived state of a builder image for the current desired image key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BuilderImageState {
    /// No desired image can be derived for this workspace and platform.
    Unsupported,
    /// The builder has a successfully baked image matching the desired key.
    Current,
    /// A bake of the desired key is in progress.
    Baking,
    /// A bake of the desired key failed and has not been restarted.
    Failed,
    /// A successful image exists, but its key differs from the desired key.
    Stale,
    /// No successful, in-flight or failed image matches the desired key.
    Unbuilt,
}

/// How job admission responds when the desired builder image is unavailable.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuilderImageDriftPolicy {
    /// Admit the job and report why the desired image is unavailable.
    #[default]
    Warn,
    /// Keep the job pending until the desired image is available.
    Wait,
    /// Refuse admission and report how to make the image available.
    Refuse,
}

impl FromStr for BuilderImageDriftPolicy {
    type Err = &'static str;

    /// Parse exactly `warn`, `wait` or `refuse`.
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "warn" => Ok(Self::Warn),
            "wait" => Ok(Self::Wait),
            "refuse" => Ok(Self::Refuse),
            _ => Err("expected one of: warn, wait, refuse"),
        }
    }
}

/// The decision made by the builder image drift gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuilderImageDriftDecision {
    /// Admit directly because the image is current or image support is absent.
    Admit,
    /// Admit while surfacing a drift diagnostic.
    Warn,
    /// Keep admission pending while the desired image is baked.
    Wait,
    /// Refuse admission until the image issue is remediated.
    Refuse,
}

/// The observed image lifecycle state and the policy decision for admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuilderImageDriftEvaluation {
    pub state: BuilderImageState,
    pub decision: BuilderImageDriftDecision,
    /// Diagnostic or remediation text for drift states, absent otherwise.
    pub reason: Option<&'static str>,
}

/// Evaluate one observed image state without changing or hiding that state.
pub fn evaluate_builder_image_policy(
    state: BuilderImageState,
    policy: BuilderImageDriftPolicy,
) -> BuilderImageDriftEvaluation {
    let reason = match state {
        BuilderImageState::Stale => {
            "last baked image does not match the desired key; bake the desired image"
        }
        BuilderImageState::Baking => {
            "desired image bake is in progress; wait for the matching bake to finish"
        }
        BuilderImageState::Unbuilt => "desired image has not been built; start a bake",
        BuilderImageState::Failed => "desired image bake failed; retry the bake",
        BuilderImageState::Unsupported | BuilderImageState::Current => {
            return BuilderImageDriftEvaluation {
                state,
                decision: BuilderImageDriftDecision::Admit,
                reason: None,
            };
        }
    };
    let decision = match policy {
        BuilderImageDriftPolicy::Warn => BuilderImageDriftDecision::Warn,
        BuilderImageDriftPolicy::Wait => BuilderImageDriftDecision::Wait,
        BuilderImageDriftPolicy::Refuse => BuilderImageDriftDecision::Refuse,
    };
    BuilderImageDriftEvaluation {
        state,
        decision,
        reason: Some(reason),
    }
}

/// A token identifying one bake attempt for a builder image target.
///
/// Tokens are issued by [`BuilderImageRecords::begin_bake`] and must be passed
/// back to complete or fail that exact attempt. A superseded token has no effect.
#[derive(Debug, Clone)]
pub struct BuilderImageBakeId {
    target: BuilderImageTarget,
    generation: u64,
    attempt: Arc<()>,
}

impl PartialEq for BuilderImageBakeId {
    fn eq(&self, other: &Self) -> bool {
        self.target == other.target
            && self.generation == other.generation
            && Arc::ptr_eq(&self.attempt, &other.attempt)
    }
}

impl Eq for BuilderImageBakeId {}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BuilderImageBake {
    id: BuilderImageBakeId,
    image_key: String,
}

/// Lifecycle information for one keyed builder image target.
///
/// The last successful key is kept separately from a pending or failed key so
/// that a failed refresh does not erase a usable older image.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuilderImageRecord {
    baked_key: Option<String>,
    in_flight: Option<BuilderImageBake>,
    failed_key: Option<String>,
}

impl BuilderImageRecord {
    /// Last successfully baked image key, if any.
    pub fn baked_key(&self) -> Option<&str> {
        self.baked_key.as_deref()
    }

    /// Image key for the active bake, if any.
    pub fn in_flight_key(&self) -> Option<&str> {
        self.in_flight.as_ref().map(|bake| bake.image_key.as_str())
    }

    /// Image key whose most recent bake failed, if any.
    pub fn failed_key(&self) -> Option<&str> {
        self.failed_key.as_deref()
    }
}

/// In-memory image lifecycle records keyed by builder, workspace and platform.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuilderImageRecords {
    records: BTreeMap<BuilderImageTarget, BuilderImageRecord>,
    next_generation: u64,
}

impl BuilderImageRecords {
    /// Begin a bake and return its completion token.
    ///
    /// Starting a new attempt supersedes any previous in-flight attempt for the
    /// same target and clears that target's failed key. `None` indicates that
    /// the generation counter is exhausted; no record is changed in that case.
    pub fn begin_bake(
        &mut self,
        target: BuilderImageTarget,
        image_key: impl Into<String>,
    ) -> Option<BuilderImageBakeId> {
        let generation = self.next_generation.checked_add(1)?;
        let id = BuilderImageBakeId {
            target: target.clone(),
            generation,
            attempt: Arc::new(()),
        };
        let record = self.records.entry(target).or_default();
        record.failed_key = None;
        record.in_flight = Some(BuilderImageBake {
            id: id.clone(),
            image_key: image_key.into(),
        });
        self.next_generation = generation;
        Some(id)
    }

    /// Record success only if `id` still identifies the current bake attempt.
    pub fn complete_bake(&mut self, id: &BuilderImageBakeId) -> bool {
        let Some(record) = self.records.get_mut(&id.target) else {
            return false;
        };
        let Some(bake) = record.in_flight.as_ref() else {
            return false;
        };
        if &bake.id != id {
            return false;
        }
        let image_key = bake.image_key.clone();
        record.baked_key = Some(image_key);
        record.failed_key = None;
        record.in_flight = None;
        true
    }

    /// Record failure only if `id` still identifies the current bake attempt.
    pub fn fail_bake(&mut self, id: &BuilderImageBakeId) -> bool {
        let Some(record) = self.records.get_mut(&id.target) else {
            return false;
        };
        let Some(bake) = record.in_flight.as_ref() else {
            return false;
        };
        if &bake.id != id {
            return false;
        }
        let image_key = bake.image_key.clone();
        record.failed_key = Some(image_key);
        record.in_flight = None;
        true
    }

    /// The record for one target, if a bake has been started for it.
    pub fn record(&self, target: &BuilderImageTarget) -> Option<&BuilderImageRecord> {
        self.records.get(target)
    }

    /// Derive lifecycle state from the record and the current desired key.
    pub fn state(
        &self,
        target: &BuilderImageTarget,
        desired_key: Option<&str>,
    ) -> BuilderImageState {
        let Some(desired_key) = desired_key else {
            return BuilderImageState::Unsupported;
        };
        let Some(record) = self.records.get(target) else {
            return BuilderImageState::Unbuilt;
        };
        if record.in_flight_key() == Some(desired_key) {
            return BuilderImageState::Baking;
        }
        if record.baked_key() == Some(desired_key) {
            return BuilderImageState::Current;
        }
        if record.failed_key() == Some(desired_key) {
            return BuilderImageState::Failed;
        }
        if record.baked_key().is_some() {
            return BuilderImageState::Stale;
        }
        BuilderImageState::Unbuilt
    }
}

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

    fn image_target() -> BuilderImageTarget {
        BuilderImageTarget::new("build-host-1", "/work/example", "linux/amd64")
    }

    #[test]
    fn builder_image_drift_policy_parses_exact_spellings_and_defaults_to_warn() {
        assert_eq!(
            "warn".parse::<BuilderImageDriftPolicy>(),
            Ok(BuilderImageDriftPolicy::Warn)
        );
        assert_eq!(
            "wait".parse::<BuilderImageDriftPolicy>(),
            Ok(BuilderImageDriftPolicy::Wait)
        );
        assert_eq!(
            "refuse".parse::<BuilderImageDriftPolicy>(),
            Ok(BuilderImageDriftPolicy::Refuse)
        );
        assert_eq!(
            BuilderImageDriftPolicy::default(),
            BuilderImageDriftPolicy::Warn
        );
        assert!("WARN".parse::<BuilderImageDriftPolicy>().is_err());
        assert!(" warn".parse::<BuilderImageDriftPolicy>().is_err());
        assert!("allow".parse::<BuilderImageDriftPolicy>().is_err());
    }

    #[test]
    fn builder_image_policy_evaluator_covers_every_state_and_policy() {
        let drift_decisions = [
            BuilderImageDriftDecision::Warn,
            BuilderImageDriftDecision::Wait,
            BuilderImageDriftDecision::Refuse,
        ];
        let cases = [
            (
                BuilderImageState::Unsupported,
                [BuilderImageDriftDecision::Admit; 3],
                false,
            ),
            (
                BuilderImageState::Current,
                [BuilderImageDriftDecision::Admit; 3],
                false,
            ),
            (BuilderImageState::Stale, drift_decisions, true),
            (BuilderImageState::Baking, drift_decisions, true),
            (BuilderImageState::Unbuilt, drift_decisions, true),
            (BuilderImageState::Failed, drift_decisions, true),
        ];
        let policies = [
            BuilderImageDriftPolicy::Warn,
            BuilderImageDriftPolicy::Wait,
            BuilderImageDriftPolicy::Refuse,
        ];

        for (state, expected_decisions, has_reason) in cases {
            for (index, policy) in policies.into_iter().enumerate() {
                let evaluation = evaluate_builder_image_policy(state, policy);
                assert_eq!(evaluation.state, state, "{state:?} with {policy:?}");
                assert_eq!(
                    evaluation.decision, expected_decisions[index],
                    "{state:?} with {policy:?}"
                );
                assert_eq!(
                    evaluation.reason.is_some(),
                    has_reason,
                    "{state:?} with {policy:?}"
                );
            }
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

    #[test]
    fn builder_image_states_cover_all_six_lifecycle_states() {
        let target = image_target();

        let unsupported = BuilderImageRecords::default();
        assert_eq!(
            unsupported.state(&target, None),
            BuilderImageState::Unsupported
        );

        let unbuilt = BuilderImageRecords::default();
        assert_eq!(
            unbuilt.state(&target, Some("desired")),
            BuilderImageState::Unbuilt
        );

        let mut baking = BuilderImageRecords::default();
        let baking_id = baking
            .begin_bake(target.clone(), "desired")
            .expect("generation is available");
        assert_eq!(
            baking.state(&target, Some("desired")),
            BuilderImageState::Baking
        );
        assert!(baking.fail_bake(&baking_id));
        assert_eq!(
            baking.state(&target, Some("desired")),
            BuilderImageState::Failed
        );

        let mut current = BuilderImageRecords::default();
        let current_id = current
            .begin_bake(target.clone(), "desired")
            .expect("generation is available");
        assert!(current.complete_bake(&current_id));
        assert_eq!(
            current.state(&target, Some("desired")),
            BuilderImageState::Current
        );

        assert_eq!(
            current.state(&target, Some("changed")),
            BuilderImageState::Stale
        );
    }

    #[test]
    fn a_stale_completed_bake_keeps_its_successful_key() {
        let target = image_target();
        let mut records = BuilderImageRecords::default();
        let bake = records
            .begin_bake(target.clone(), "old")
            .expect("generation is available");

        assert!(records.complete_bake(&bake));
        let record = records.record(&target).expect("bake creates a record");
        assert_eq!(record.baked_key(), Some("old"));
        assert_eq!(record.in_flight_key(), None);
        assert_eq!(record.failed_key(), None);
        assert_eq!(
            records.state(&target, Some("new")),
            BuilderImageState::Stale
        );
    }

    #[test]
    fn a_failed_bake_can_be_restarted_for_the_same_key() {
        let target = image_target();
        let mut records = BuilderImageRecords::default();
        let previous = records
            .begin_bake(target.clone(), "previous")
            .expect("generation is available");
        assert!(records.complete_bake(&previous));

        let failed = records
            .begin_bake(target.clone(), "desired")
            .expect("generation is available");
        assert!(records.fail_bake(&failed));
        assert_eq!(
            records.state(&target, Some("desired")),
            BuilderImageState::Failed
        );
        assert_eq!(
            records
                .record(&target)
                .expect("bake creates a record")
                .baked_key(),
            Some("previous")
        );

        let restarted = records
            .begin_bake(target.clone(), "desired")
            .expect("generation is available");
        assert_ne!(failed, restarted);
        assert_eq!(
            records.state(&target, Some("desired")),
            BuilderImageState::Baking
        );
        let record = records.record(&target).expect("bake creates a record");
        assert_eq!(record.failed_key(), None);
        assert_eq!(record.in_flight_key(), Some("desired"));
    }

    #[test]
    fn late_completion_cannot_replace_a_newer_bake() {
        let target = image_target();
        let mut records = BuilderImageRecords::default();
        let older = records
            .begin_bake(target.clone(), "old")
            .expect("generation is available");
        let newer = records
            .begin_bake(target.clone(), "new")
            .expect("generation is available");

        assert!(!records.complete_bake(&older));
        assert_eq!(
            records.state(&target, Some("new")),
            BuilderImageState::Baking
        );
        assert!(records.complete_bake(&newer));
        let record = records.record(&target).expect("bake creates a record");
        assert_eq!(record.baked_key(), Some("new"));
        assert_eq!(
            records.state(&target, Some("old")),
            BuilderImageState::Stale
        );
    }

    #[test]
    fn bake_tokens_cannot_cross_record_owners() {
        let target = image_target();
        let mut first_owner = BuilderImageRecords::default();
        let first = first_owner
            .begin_bake(target.clone(), "desired")
            .expect("generation is available");
        let mut second_owner = BuilderImageRecords::default();
        let second = second_owner
            .begin_bake(target.clone(), "desired")
            .expect("generation is available");

        assert_ne!(first, second);
        assert!(!second_owner.complete_bake(&first));
        assert!(!second_owner.fail_bake(&first));
        assert_eq!(
            second_owner.state(&target, Some("desired")),
            BuilderImageState::Baking
        );
        let record = second_owner
            .record(&target)
            .expect("second bake creates a record");
        assert_eq!(record.in_flight_key(), Some("desired"));
        assert_eq!(record.baked_key(), None);
        assert_eq!(record.failed_key(), None);
        assert!(second_owner.complete_bake(&second));
    }

    #[test]
    fn image_records_are_isolated_by_builder_workspace_and_platform() {
        let target = image_target();
        let mut records = BuilderImageRecords::default();
        let bake = records
            .begin_bake(target.clone(), "desired")
            .expect("generation is available");
        assert!(records.complete_bake(&bake));

        for other in [
            BuilderImageTarget::new("build-host-2", "/work/example", "linux/amd64"),
            BuilderImageTarget::new("build-host-1", "/work/other", "linux/amd64"),
            BuilderImageTarget::new("build-host-1", "/work/example", "linux/arm64"),
        ] {
            assert_eq!(
                records.state(&other, Some("desired")),
                BuilderImageState::Unbuilt
            );
        }
    }
}
