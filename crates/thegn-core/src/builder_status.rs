//! Builder status: the pure state machine and the `schema 1` JSON snapshot
//! for the ssh builders thegn polls.
//!
//! Each poll runs the headroom probe and reads the job queue through the
//! builder's existing ControlMaster (`thegn-svc`). This module owns what the
//! poll result means: a heartbeat that goes **stale** after 15 s without a
//! successful poll and is **down** after 60 s. Its state rules are pure; its
//! synchronous SQLite adapter runs outside the host event loop.
//!
//! Clock: a heartbeat age is the observer's monotonic time since its last
//! successful poll. Only differences on that one clock are compared, so the
//! builder's wall clock (which may be skewed or wrong) never enters the state.
//!
//! The snapshot ([`BuilderSnapshot`]) is schema version [`SNAPSHOT_SCHEMA`].
//! A builder that was never polled successfully is `unknown`, not `down`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::builder_image::BuilderImageTarget;
use crate::host_probe::{Headroom, JobCounts};

static NEXT_IMAGE_ATTEMPT: AtomicU64 = AtomicU64::new(0);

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
    owner: BuilderImageBakeOwner,
    generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BuilderImageBakeOwner {
    InMemory,
    Store(Vec<u8>),
}

impl PartialEq for BuilderImageBakeId {
    fn eq(&self, other: &Self) -> bool {
        self.target == other.target
            && self.owner == other.owner
            && self.generation == other.generation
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
        let generation = NEXT_IMAGE_ATTEMPT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                current.checked_add(1)
            })
            .ok()?
            .checked_add(1)?;
        self.begin_bake_at_generation(
            target,
            image_key,
            BuilderImageBakeOwner::InMemory,
            generation,
        )
    }

    fn begin_bake_at_generation(
        &mut self,
        target: BuilderImageTarget,
        image_key: impl Into<String>,
        owner: BuilderImageBakeOwner,
        generation: u64,
    ) -> Option<BuilderImageBakeId> {
        if generation <= self.next_generation {
            return None;
        }
        let id = BuilderImageBakeId {
            target: target.clone(),
            owner,
            generation,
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

/// Process-shared SQLite storage for builder image lifecycle records.
///
/// Methods perform synchronous storage I/O. Call them from a blocking worker,
/// not from the host event loop. Each operation opens its own connection so
/// independently opened handles and processes observe the same records.
#[derive(Debug, Clone)]
pub struct BuilderImageRecordsStore {
    path: PathBuf,
}

impl BuilderImageRecordsStore {
    /// Open or create the SQLite store at `path`.
    pub fn open(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let path = path.as_ref();
        anyhow::ensure!(
            !path.as_os_str().is_empty() && path != Path::new(":memory:"),
            "builder image store requires a filesystem path"
        );
        let store = Self {
            path: path.to_path_buf(),
        };
        let connection = open_image_store_connection(&store.path)?;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS builder_image_records (
                builder TEXT NOT NULL,
                workspace TEXT NOT NULL,
                platform TEXT NOT NULL,
                baked_key TEXT,
                in_flight_key TEXT,
                in_flight_generation INTEGER,
                failed_key TEXT,
                PRIMARY KEY (builder, workspace, platform)
             );
             CREATE TABLE IF NOT EXISTS builder_image_record_meta (
                singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                next_generation INTEGER NOT NULL
             );
             INSERT OR IGNORE INTO builder_image_record_meta (singleton, next_generation)
             VALUES (1, 0);
             CREATE TABLE IF NOT EXISTS builder_image_record_owner (
                singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                owner_id BLOB NOT NULL
             );
             INSERT OR IGNORE INTO builder_image_record_owner (singleton, owner_id)
             VALUES (1, randomblob(16));",
        )?;
        Ok(store)
    }

    /// Begin a bake, persisting its target, exact image key and attempt identity.
    pub fn begin_bake(
        &self,
        target: BuilderImageTarget,
        image_key: impl Into<String>,
    ) -> anyhow::Result<Option<BuilderImageBakeId>> {
        let image_key = image_key.into();
        let mut connection = open_image_store_connection(&self.path)?;
        let transaction =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let owner = image_store_owner(&transaction)?;
        let owner = BuilderImageBakeOwner::Store(owner);
        let mut records = load_image_records(&transaction, &target, &owner)?;
        let generation: i64 = transaction.query_row(
            "SELECT next_generation FROM builder_image_record_meta WHERE singleton = 1",
            [],
            |row| row.get(0),
        )?;
        let generation = u64::try_from(generation)
            .map_err(|_| anyhow::anyhow!("builder image generation is negative"))?;
        records.next_generation = generation;
        let Some(next_generation) = generation.checked_add(1) else {
            transaction.rollback()?;
            return Ok(None);
        };
        let Some(id) =
            records.begin_bake_at_generation(target.clone(), image_key, owner, next_generation)
        else {
            transaction.rollback()?;
            return Ok(None);
        };
        persist_image_record(&transaction, &records, &target)?;
        transaction.execute(
            "UPDATE builder_image_record_meta SET next_generation = ?1 WHERE singleton = 1",
            [i64::try_from(id.generation)
                .map_err(|_| anyhow::anyhow!("builder image generation exceeds SQLite range"))?],
        )?;
        transaction.commit()?;
        Ok(Some(id))
    }

    /// Complete a bake only while its attempt identity is still active.
    pub fn complete_bake(&self, id: &BuilderImageBakeId) -> anyhow::Result<bool> {
        self.finish_bake(id, true)
    }

    /// Fail a bake only while its attempt identity is still active.
    pub fn fail_bake(&self, id: &BuilderImageBakeId) -> anyhow::Result<bool> {
        self.finish_bake(id, false)
    }

    fn finish_bake(&self, id: &BuilderImageBakeId, success: bool) -> anyhow::Result<bool> {
        let mut connection = open_image_store_connection(&self.path)?;
        let transaction =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let owner = BuilderImageBakeOwner::Store(image_store_owner(&transaction)?);
        let mut records = load_image_records(&transaction, &id.target, &owner)?;
        let active = records
            .record(&id.target)
            .and_then(|record| record.in_flight.as_ref())
            .is_some_and(|bake| bake.id == *id);
        if !active {
            transaction.rollback()?;
            return Ok(false);
        }
        let changed = if success {
            records.complete_bake(id)
        } else {
            records.fail_bake(id)
        };
        if changed {
            persist_image_record(&transaction, &records, &id.target)?;
        }
        transaction.commit()?;
        Ok(changed)
    }

    /// Read a target's persisted lifecycle record.
    pub fn record(
        &self,
        target: &BuilderImageTarget,
    ) -> anyhow::Result<Option<BuilderImageRecord>> {
        let connection = open_image_store_connection(&self.path)?;
        let owner = BuilderImageBakeOwner::Store(image_store_owner(&connection)?);
        let records = load_image_records(&connection, target, &owner)?;
        Ok(records.record(target).cloned())
    }

    /// Derive lifecycle state from the persisted record and current desired key.
    pub fn state(
        &self,
        target: &BuilderImageTarget,
        desired_key: Option<&str>,
    ) -> anyhow::Result<BuilderImageState> {
        let connection = open_image_store_connection(&self.path)?;
        let owner = BuilderImageBakeOwner::Store(image_store_owner(&connection)?);
        let records = load_image_records(&connection, target, &owner)?;
        Ok(records.state(target, desired_key))
    }
}

fn load_image_records(
    connection: &rusqlite::Connection,
    target: &BuilderImageTarget,
    owner: &BuilderImageBakeOwner,
) -> anyhow::Result<BuilderImageRecords> {
    use rusqlite::OptionalExtension;

    let row = connection
        .query_row(
            "SELECT baked_key, in_flight_key, in_flight_generation, failed_key
             FROM builder_image_records
             WHERE builder = ?1 AND workspace = ?2 AND platform = ?3",
            rusqlite::params![target.builder, target.workspace, target.platform],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()?;
    let mut records = BuilderImageRecords::default();
    if let Some((baked_key, in_flight_key, generation, failed_key)) = row {
        let in_flight = match (in_flight_key, generation) {
            (Some(image_key), Some(generation)) => {
                let generation = u64::try_from(generation)
                    .map_err(|_| anyhow::anyhow!("builder image generation is negative"))?;
                let id = BuilderImageBakeId {
                    target: target.clone(),
                    owner: owner.clone(),
                    generation,
                };
                records.next_generation = generation;
                Some(BuilderImageBake { id, image_key })
            }
            (None, None) => None,
            _ => anyhow::bail!("inconsistent builder image in-flight record"),
        };
        let record = BuilderImageRecord {
            baked_key,
            in_flight,
            failed_key,
        };
        records.records.insert(target.clone(), record);
    }
    Ok(records)
}

fn open_image_store_connection(path: &Path) -> anyhow::Result<rusqlite::Connection> {
    crate::fsperm::prepare_owner_only_regular_file(path)?;
    let connection = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
            | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    Ok(connection)
}

fn image_store_owner(connection: &rusqlite::Connection) -> anyhow::Result<Vec<u8>> {
    Ok(connection.query_row(
        "SELECT owner_id FROM builder_image_record_owner WHERE singleton = 1",
        [],
        |row| row.get(0),
    )?)
}

fn persist_image_record(
    connection: &rusqlite::Connection,
    records: &BuilderImageRecords,
    target: &BuilderImageTarget,
) -> anyhow::Result<()> {
    let Some(record) = records.record(target) else {
        return Ok(());
    };
    let (in_flight_key, generation) = record
        .in_flight
        .as_ref()
        .map(|bake| (Some(bake.image_key.as_str()), Some(bake.id.generation)))
        .unwrap_or((None, None));
    connection.execute(
        "INSERT INTO builder_image_records
            (builder, workspace, platform, baked_key, in_flight_key,
             in_flight_generation, failed_key)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(builder, workspace, platform) DO UPDATE SET
            baked_key = excluded.baked_key,
            in_flight_key = excluded.in_flight_key,
            in_flight_generation = excluded.in_flight_generation,
            failed_key = excluded.failed_key",
        rusqlite::params![
            target.builder,
            target.workspace,
            target.platform,
            record.baked_key,
            in_flight_key,
            generation.map(i64::try_from).transpose()?,
            record.failed_key,
        ],
    )?;
    Ok(())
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
            disk_free_available: true,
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

    #[test]
    fn independent_image_record_stores_share_lifecycle_and_retain_success_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("builder-images.sqlite");
        let writer = BuilderImageRecordsStore::open(&path).unwrap();
        let reader = BuilderImageRecordsStore::open(&path).unwrap();
        let target = image_target();

        let initial = writer
            .begin_bake(target.clone(), "confirmed")
            .unwrap()
            .unwrap();
        assert_eq!(
            reader.state(&target, Some("confirmed")).unwrap(),
            BuilderImageState::Baking
        );
        assert!(reader.complete_bake(&initial).unwrap());
        assert_eq!(
            writer.state(&target, Some("confirmed")).unwrap(),
            BuilderImageState::Current
        );

        let refresh = writer
            .begin_bake(target.clone(), "refresh")
            .unwrap()
            .unwrap();
        assert_eq!(
            reader.state(&target, Some("refresh")).unwrap(),
            BuilderImageState::Baking
        );
        assert!(reader.fail_bake(&refresh).unwrap());
        let record = writer.record(&target).unwrap().unwrap();
        assert_eq!(record.baked_key(), Some("confirmed"));
        assert_eq!(record.failed_key(), Some("refresh"));
        assert_eq!(
            reader.state(&target, Some("refresh")).unwrap(),
            BuilderImageState::Failed
        );
    }

    #[test]
    fn shared_store_rejects_stale_success_and_failure_for_superseded_attempts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("builder-images.sqlite");
        let first = BuilderImageRecordsStore::open(&path).unwrap();
        let second = BuilderImageRecordsStore::open(&path).unwrap();
        let target = image_target();

        let stale_success = first
            .begin_bake(target.clone(), "same-key")
            .unwrap()
            .unwrap();
        let current = second
            .begin_bake(target.clone(), "same-key")
            .unwrap()
            .unwrap();
        assert!(!first.complete_bake(&stale_success).unwrap());
        assert!(!first.fail_bake(&stale_success).unwrap());
        assert_eq!(
            first.state(&target, Some("same-key")).unwrap(),
            BuilderImageState::Baking
        );
        assert!(first.complete_bake(&current).unwrap());

        let stale_failure = first
            .begin_bake(target.clone(), "same-key")
            .unwrap()
            .unwrap();
        let current = second
            .begin_bake(target.clone(), "same-key")
            .unwrap()
            .unwrap();
        assert!(!first.fail_bake(&stale_failure).unwrap());
        assert!(!first.complete_bake(&stale_failure).unwrap());
        assert_eq!(
            first.state(&target, Some("same-key")).unwrap(),
            BuilderImageState::Baking
        );
        assert!(second.fail_bake(&current).unwrap());
    }

    #[test]
    fn store_tokens_are_bound_to_their_database_owner() {
        let dir = tempfile::tempdir().unwrap();
        let first_path = dir.path().join("first.sqlite");
        let second_path = dir.path().join("second.sqlite");
        let first_store = BuilderImageRecordsStore::open(&first_path).unwrap();
        let second_store = BuilderImageRecordsStore::open(&second_path).unwrap();
        let second_handle = BuilderImageRecordsStore::open(&second_path).unwrap();
        let target = image_target();
        let mut memory_records = BuilderImageRecords::default();
        let memory_attempt = memory_records.begin_bake(target.clone(), "memory").unwrap();

        let foreign_success = first_store
            .begin_bake(target.clone(), "foreign-success")
            .unwrap()
            .unwrap();
        let destination_success = second_store
            .begin_bake(target.clone(), "destination-success")
            .unwrap()
            .unwrap();
        assert!(!second_store.complete_bake(&foreign_success).unwrap());
        assert!(!second_store.fail_bake(&foreign_success).unwrap());
        assert!(!second_store.complete_bake(&memory_attempt).unwrap());
        assert_eq!(
            second_store
                .state(&target, Some("destination-success"))
                .unwrap(),
            BuilderImageState::Baking
        );
        assert!(second_handle.complete_bake(&destination_success).unwrap());

        let foreign_failure = first_store
            .begin_bake(target.clone(), "foreign-failure")
            .unwrap()
            .unwrap();
        let destination_failure = second_store
            .begin_bake(target.clone(), "destination-failure")
            .unwrap()
            .unwrap();
        assert!(!second_store.complete_bake(&foreign_failure).unwrap());
        assert!(!second_store.fail_bake(&foreign_failure).unwrap());
        assert_eq!(
            second_store
                .state(&target, Some("destination-failure"))
                .unwrap(),
            BuilderImageState::Baking
        );
        assert!(second_handle.fail_bake(&destination_failure).unwrap());
    }

    #[test]
    fn store_rejects_connection_local_database_paths() {
        assert!(BuilderImageRecordsStore::open(":memory:").is_err());
        assert!(BuilderImageRecordsStore::open("").is_err());
    }

    #[test]
    fn store_creates_fresh_database_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("builder-images.sqlite");
        let _store = BuilderImageRecordsStore::open(&path).unwrap();
        if crate::fsperm::mode_bits(&path).unwrap().is_none() {
            return;
        }
        assert_eq!(crate::fsperm::mode_bits(&path).unwrap(), Some(0o600));
    }

    #[test]
    fn store_tightens_database_file_to_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("builder-images.sqlite");
        let _first = BuilderImageRecordsStore::open(&path).unwrap();
        if crate::fsperm::mode_bits(&path).unwrap().is_none() {
            return;
        }
        crate::fsperm::set_mode_for_test(&path, 0o644).unwrap();
        let _reopened = BuilderImageRecordsStore::open(&path).unwrap();
        assert_eq!(crate::fsperm::mode_bits(&path).unwrap(), Some(0o600));
    }

    #[test]
    fn store_refuses_symlink_path_without_changing_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("owned-tool");
        let link = dir.path().join("builder-images.sqlite");
        std::fs::write(&target, "#!/bin/sh\nexit 0\n").unwrap();
        if !crate::testenv::symlink_file(&target, &link).unwrap() {
            return;
        }
        if crate::fsperm::mode_bits(&target).unwrap().is_none() {
            return;
        }
        crate::fsperm::set_mode_for_test(&target, 0o755).unwrap();
        assert!(BuilderImageRecordsStore::open(&link).is_err());
        assert_eq!(crate::fsperm::mode_bits(&target).unwrap(), Some(0o755));
    }

    #[test]
    fn store_refuses_hard_link_alias_without_changing_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("owned-tool");
        let alias = dir.path().join("builder-images.sqlite");
        std::fs::write(&target, "#!/bin/sh\nexit 0\n").unwrap();
        if crate::fsperm::mode_bits(&target).unwrap().is_none() {
            return;
        }
        if std::fs::hard_link(&target, &alias).is_err() {
            return;
        }
        crate::fsperm::set_mode_for_test(&target, 0o755).unwrap();
        assert!(BuilderImageRecordsStore::open(&alias).is_err());
        assert_eq!(crate::fsperm::mode_bits(&target).unwrap(), Some(0o755));
    }

    #[test]
    fn store_refuses_untrusted_writable_directory() {
        let dir = tempfile::tempdir().unwrap();
        if crate::fsperm::mode_bits(dir.path()).unwrap().is_none() {
            return;
        }
        crate::fsperm::set_mode_for_test(dir.path(), 0o777).unwrap();
        let path = dir.path().join("builder-images.sqlite");
        assert!(BuilderImageRecordsStore::open(&path).is_err());
        assert!(!path.exists());
    }
}
