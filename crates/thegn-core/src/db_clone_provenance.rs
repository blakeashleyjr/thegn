//! Durable, credential-free provenance for cloned workspace destinations.

use anyhow::{Result, bail};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

use crate::db::Db;

pub const MAX_CLONE_PROVENANCE_ROWS: i64 = 1024;
const MAX_DEST_BYTES: usize = 4096;
const MAX_ORIGIN_BYTES: usize = 2048;
const MAX_LABEL_BYTES: usize = 128;
const MAX_VERSION_BYTES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CloneProvenanceState {
    Cloning,
    Complete,
    Abandoned,
}

impl CloneProvenanceState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cloning => "cloning",
            Self::Complete => "complete",
            Self::Abandoned => "abandoned",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "cloning" => Some(Self::Cloning),
            "complete" => Some(Self::Complete),
            "abandoned" => Some(Self::Abandoned),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct NewCloneProvenance<'a> {
    pub dest: &'a str,
    pub canonical_origin: &'a str,
    pub label: &'a str,
    pub clone_pid: u32,
    pub thegn_version: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CloneProvenance {
    pub dest: String,
    pub canonical_origin: String,
    pub label: String,
    pub state: CloneProvenanceState,
    pub clone_pid: Option<u32>,
    pub thegn_version: String,
    pub started_at: i64,
    pub validated_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProvenanceStatus {
    Verified,
    OriginChanged,
    Missing,
    Unverifiable,
    Cloning,
    Interrupted,
    Abandoned,
}

impl ProvenanceStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::OriginChanged => "origin-changed",
            Self::Missing => "missing",
            Self::Unverifiable => "unverifiable",
            Self::Cloning => "cloning",
            Self::Interrupted => "interrupted",
            Self::Abandoned => "abandoned",
        }
    }
}

pub fn validate_new_clone_provenance(new: &NewCloneProvenance<'_>) -> Result<()> {
    if !std::path::Path::new(new.dest).is_absolute() {
        bail!("clone destination must be absolute");
    }
    if new.dest.len() > MAX_DEST_BYTES {
        bail!("clone destination exceeds {MAX_DEST_BYTES} bytes");
    }
    if new.canonical_origin.len() > MAX_ORIGIN_BYTES {
        bail!("canonical origin exceeds {MAX_ORIGIN_BYTES} bytes");
    }
    let Some((_, authority_and_path)) = new.canonical_origin.split_once("://") else {
        bail!("canonical origin must contain ://");
    };
    let authority = authority_and_path
        .split_once('/')
        .map_or(authority_and_path, |(authority, _)| authority);
    if authority.contains('@') {
        bail!("canonical origin must not carry credentials");
    }
    if new.label.is_empty() {
        bail!("clone label must not be empty");
    }
    if new.label.len() > MAX_LABEL_BYTES {
        bail!("clone label exceeds {MAX_LABEL_BYTES} bytes");
    }
    if new.thegn_version.is_empty() {
        bail!("thegn version must not be empty");
    }
    if new.thegn_version.len() > MAX_VERSION_BYTES {
        bail!("thegn version exceeds {MAX_VERSION_BYTES} bytes");
    }
    if [new.dest, new.canonical_origin, new.label, new.thegn_version]
        .iter()
        .any(|field| field.chars().any(char::is_control))
    {
        bail!("clone provenance fields must not contain control characters");
    }
    if new.clone_pid == 0 {
        bail!("clone pid must be nonzero");
    }
    Ok(())
}

pub fn classify_clone_provenance(
    row: &CloneProvenance,
    dest_present: bool,
    observed_origin: Option<&str>,
    owner_alive: bool,
) -> ProvenanceStatus {
    match row.state {
        CloneProvenanceState::Abandoned => ProvenanceStatus::Abandoned,
        CloneProvenanceState::Cloning => {
            if owner_alive {
                ProvenanceStatus::Cloning
            } else {
                ProvenanceStatus::Interrupted
            }
        }
        CloneProvenanceState::Complete => {
            if !dest_present {
                ProvenanceStatus::Missing
            } else {
                match observed_origin {
                    None => ProvenanceStatus::Unverifiable,
                    Some(origin) if origin == row.canonical_origin => ProvenanceStatus::Verified,
                    Some(_) => ProvenanceStatus::OriginChanged,
                }
            }
        }
    }
}

impl Db {
    pub fn begin_clone_provenance(
        &self,
        new: &NewCloneProvenance<'_>,
        owner_alive: &dyn Fn(u32) -> bool,
    ) -> Result<bool> {
        validate_new_clone_provenance(new)?;
        // Immediate: the row check and the takeover write are one read-then-write
        // unit; a deferred transaction can fail the upgrade with
        // SQLITE_BUSY_SNAPSHOT instead of waiting out the busy timeout.
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        let existing: Option<(String, Option<i64>)> = tx
            .query_row(
                "SELECT state, clone_pid FROM workspace_clone_provenance WHERE dest=?1",
                [new.dest],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((state, Some(pid))) = existing
            && state == CloneProvenanceState::Cloning.as_str()
            && u32::try_from(pid).is_ok_and(|pid| pid != new.clone_pid && owner_alive(pid))
        {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO workspace_clone_provenance
                (dest, canonical_origin, label, state, clone_pid, thegn_version, started_at, validated_at)
             VALUES (?1, ?2, ?3, 'cloning', ?4, ?5, ?6, NULL)
             ON CONFLICT(dest) DO UPDATE SET
                canonical_origin=excluded.canonical_origin,
                label=excluded.label,
                state='cloning',
                clone_pid=excluded.clone_pid,
                thegn_version=excluded.thegn_version,
                started_at=excluded.started_at,
                validated_at=NULL",
            params![
                new.dest,
                new.canonical_origin,
                new.label,
                i64::from(new.clone_pid),
                new.thegn_version,
                crate::util::now()
            ],
        )?;
        // Prune to the newest MAX terminal rows, but never the row just written
        // or any in-progress clone. The owner PID probe can be false across PID
        // namespaces, so every 'cloning' row must survive until finalized or
        // reconciled.
        let victims: Vec<(String, String, Option<i64>)> = {
            let mut statement = tx.prepare(
                "SELECT dest, state, clone_pid FROM workspace_clone_provenance
                 WHERE dest <> ?2 AND state <> 'cloning' AND dest NOT IN (
                     SELECT dest FROM workspace_clone_provenance
                     ORDER BY started_at DESC, dest ASC LIMIT ?1
                 )",
            )?;
            let rows = statement
                .query_map(params![MAX_CLONE_PROVENANCE_ROWS, new.dest], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        for (dest, state, pid) in victims {
            let live_clone = state == CloneProvenanceState::Cloning.as_str()
                && pid
                    .and_then(|pid| u32::try_from(pid).ok())
                    .is_some_and(owner_alive);
            if !live_clone {
                tx.execute(
                    "DELETE FROM workspace_clone_provenance WHERE dest=?1",
                    [&dest],
                )?;
            }
        }
        tx.commit()?;
        Ok(true)
    }

    pub fn finish_clone_provenance(
        &self,
        dest: &str,
        clone_pid: u32,
        state: CloneProvenanceState,
    ) -> Result<bool> {
        if state == CloneProvenanceState::Cloning {
            bail!("finish_clone_provenance needs a terminal state");
        }
        let validated_at = (state == CloneProvenanceState::Complete).then(crate::util::now);
        let changed = self.conn().execute(
            "UPDATE workspace_clone_provenance SET state=?1, validated_at=?2
             WHERE dest=?3 AND state='cloning' AND clone_pid=?4",
            params![state.as_str(), validated_at, dest, i64::from(clone_pid)],
        )?;
        Ok(changed == 1)
    }

    pub fn clone_provenance(&self, dest: &str) -> Result<Option<CloneProvenance>> {
        let row = self
            .conn()
            .query_row(
                "SELECT dest, canonical_origin, label, state, clone_pid, thegn_version, started_at, validated_at
                 FROM workspace_clone_provenance WHERE dest=?1",
                [dest],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<i64>>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, i64>(6)?,
                        row.get::<_, Option<i64>>(7)?,
                    ))
                },
            )
            .optional()?;
        row.map(decode_row).transpose()
    }

    pub fn recent_clone_provenance(&self, limit: i64) -> Result<Vec<CloneProvenance>> {
        let mut statement = self.conn().prepare(
            "SELECT dest, canonical_origin, label, state, clone_pid, thegn_version, started_at, validated_at
             FROM workspace_clone_provenance ORDER BY started_at DESC, dest ASC LIMIT ?1",
        )?;
        let rows = statement.query_map([limit.clamp(1, MAX_CLONE_PROVENANCE_ROWS)], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, Option<i64>>(7)?,
            ))
        })?;
        rows.map(|row| decode_row(row?)).collect()
    }

    /// Mark `cloning` rows whose owner process is gone as `abandoned` (THE-366). A row is stale when its `clone_pid` is NULL, or is not
    /// `own_pid` and `owner_alive(pid)` is false. Returns the number of rows changed. Rows in any other state are never touched.
    pub fn abandon_dead_clone_provenance(
        &self,
        own_pid: u32,
        owner_alive: &dyn Fn(u32) -> bool,
    ) -> Result<usize> {
        // Immediate: this reads the cloning rows and then updates them; a
        // deferred transaction cannot upgrade a stale snapshot under WAL
        // contention and fails instead of waiting out the busy timeout.
        let tx = Transaction::new_unchecked(self.conn(), TransactionBehavior::Immediate)?;
        let rows = {
            let mut statement = tx.prepare(
                "SELECT dest, clone_pid FROM workspace_clone_provenance
                 WHERE state='cloning' ORDER BY started_at ASC, dest ASC LIMIT ?1",
            )?;
            let rows = statement.query_map([MAX_CLONE_PROVENANCE_ROWS], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        let mut total = 0;
        for (dest, pid) in rows {
            let stale = match pid.and_then(|pid| u32::try_from(pid).ok()) {
                None => true,
                Some(pid) => pid != own_pid && !owner_alive(pid),
            };
            if stale {
                total += tx.execute(
                    "UPDATE workspace_clone_provenance SET state='abandoned', validated_at=NULL
                     WHERE dest=?1 AND state='cloning' AND clone_pid IS ?2",
                    params![dest, pid],
                )?;
            }
        }
        tx.commit()?;
        Ok(total)
    }
}

type RawCloneProvenance = (
    String,
    String,
    String,
    String,
    Option<i64>,
    String,
    i64,
    Option<i64>,
);

fn decode_row(row: RawCloneProvenance) -> Result<CloneProvenance> {
    let (dest, canonical_origin, label, state, clone_pid, thegn_version, started_at, validated_at) =
        row;
    let state = CloneProvenanceState::parse(&state)
        .ok_or_else(|| anyhow::anyhow!("unknown clone provenance state for {dest}: {state}"))?;
    Ok(CloneProvenance {
        dest,
        canonical_origin,
        label,
        state,
        clone_pid: clone_pid.and_then(|pid| u32::try_from(pid).ok()),
        thegn_version,
        started_at,
        validated_at,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        CloneProvenance, CloneProvenanceState, MAX_CLONE_PROVENANCE_ROWS, NewCloneProvenance,
        ProvenanceStatus, classify_clone_provenance, validate_new_clone_provenance,
    };
    use crate::db::Db;
    use rusqlite::OptionalExtension;

    fn new(dest: &str, pid: u32) -> NewCloneProvenance<'_> {
        NewCloneProvenance {
            dest,
            canonical_origin: "https://example.com/o/r",
            label: "r",
            clone_pid: pid,
            thegn_version: "0.1.0-test",
        }
    }

    #[test]
    fn begin_finish_complete_round_trips_and_stamps_validation() {
        let db = Db::open_memory().unwrap();
        assert!(
            db.begin_clone_provenance(&new("/ws/r", 11), &|_| false)
                .unwrap()
        );
        let cloning = db.clone_provenance("/ws/r").unwrap().unwrap();
        assert_eq!(cloning.state, CloneProvenanceState::Cloning);
        assert_eq!(cloning.clone_pid, Some(11));
        assert_eq!(cloning.validated_at, None);
        assert!(cloning.started_at > 0);
        assert!(
            db.finish_clone_provenance("/ws/r", 11, CloneProvenanceState::Complete)
                .unwrap()
        );
        let complete = db.clone_provenance("/ws/r").unwrap().unwrap();
        assert_eq!(complete.state, CloneProvenanceState::Complete);
        assert!(complete.validated_at.is_some());
        assert_eq!(complete.canonical_origin, "https://example.com/o/r");
        assert!(
            !db.finish_clone_provenance("/ws/r", 11, CloneProvenanceState::Complete)
                .unwrap()
        );
        assert!(db.clone_provenance("/ws/none").unwrap().is_none());
    }

    #[test]
    fn begin_refuses_a_live_foreign_cloner_and_takes_over_a_dead_one() {
        let db = Db::open_memory().unwrap();
        assert!(
            db.begin_clone_provenance(&new("/ws/r", 11), &|_| false)
                .unwrap()
        );
        assert!(
            !db.begin_clone_provenance(&new("/ws/r", 22), &|pid| pid == 11)
                .unwrap()
        );
        assert_eq!(
            db.clone_provenance("/ws/r").unwrap().unwrap().clone_pid,
            Some(11)
        );
        assert!(
            db.begin_clone_provenance(&new("/ws/r", 22), &|_| false)
                .unwrap()
        );
        assert_eq!(
            db.clone_provenance("/ws/r").unwrap().unwrap().clone_pid,
            Some(22)
        );
        assert!(
            db.begin_clone_provenance(&new("/ws/r", 22), &|pid| pid == 22)
                .unwrap()
        );
        db.finish_clone_provenance("/ws/r", 22, CloneProvenanceState::Complete)
            .unwrap();
        assert!(
            db.begin_clone_provenance(&new("/ws/r", 22), &|_| false)
                .unwrap()
        );
        let restarted = db.clone_provenance("/ws/r").unwrap().unwrap();
        assert_eq!(restarted.state, CloneProvenanceState::Cloning);
        assert_eq!(restarted.validated_at, None);
    }

    #[test]
    fn finish_only_updates_the_owners_cloning_row() {
        let db = Db::open_memory().unwrap();
        db.begin_clone_provenance(&new("/ws/r", 11), &|_| false)
            .unwrap();
        assert!(
            !db.finish_clone_provenance("/ws/r", 99, CloneProvenanceState::Complete)
                .unwrap()
        );
        assert_eq!(
            db.clone_provenance("/ws/r").unwrap().unwrap().state,
            CloneProvenanceState::Cloning
        );
        assert!(
            db.finish_clone_provenance("/ws/r", 11, CloneProvenanceState::Cloning)
                .is_err()
        );
        assert!(
            db.finish_clone_provenance("/ws/r", 11, CloneProvenanceState::Abandoned)
                .unwrap()
        );
        let abandoned = db.clone_provenance("/ws/r").unwrap().unwrap();
        assert_eq!(abandoned.state, CloneProvenanceState::Abandoned);
        assert_eq!(abandoned.validated_at, None);
        assert!(
            !db.finish_clone_provenance("/ws/none", 11, CloneProvenanceState::Complete)
                .unwrap()
        );
    }

    #[test]
    fn validation_refuses_credentials_controls_and_oversize_fields() {
        assert!(validate_new_clone_provenance(&new("/ws/r", 1)).is_ok());
        for origin in [
            "https://user:pw@example.com/o/r",
            "ssh://git@example.com/o/r",
            "https/example.com/o/r",
        ] {
            assert!(
                validate_new_clone_provenance(&NewCloneProvenance {
                    canonical_origin: origin,
                    ..new("/ws/r", 1)
                })
                .is_err()
            );
        }
        assert!(
            validate_new_clone_provenance(&NewCloneProvenance {
                dest: "relative/path",
                ..new("/ws/r", 1)
            })
            .is_err()
        );
        assert!(
            validate_new_clone_provenance(&NewCloneProvenance {
                dest: "/ws/\nr",
                ..new("/ws/r", 1)
            })
            .is_err()
        );
        assert!(
            validate_new_clone_provenance(&NewCloneProvenance {
                canonical_origin: "https://example.com/o/\nr",
                ..new("/ws/r", 1)
            })
            .is_err()
        );
        assert!(
            validate_new_clone_provenance(&NewCloneProvenance {
                label: "",
                ..new("/ws/r", 1)
            })
            .is_err()
        );
        assert!(
            validate_new_clone_provenance(&NewCloneProvenance {
                label: "r\n",
                ..new("/ws/r", 1)
            })
            .is_err()
        );
        assert!(
            validate_new_clone_provenance(&NewCloneProvenance {
                label: &"x".repeat(129),
                ..new("/ws/r", 1)
            })
            .is_err()
        );
        assert!(
            validate_new_clone_provenance(&NewCloneProvenance {
                thegn_version: &"x".repeat(65),
                ..new("/ws/r", 1)
            })
            .is_err()
        );
        assert!(
            validate_new_clone_provenance(&NewCloneProvenance {
                thegn_version: "0\n",
                ..new("/ws/r", 1)
            })
            .is_err()
        );
        assert!(
            validate_new_clone_provenance(&NewCloneProvenance {
                canonical_origin: &"x".repeat(2049),
                ..new("/ws/r", 1)
            })
            .is_err()
        );
        assert!(
            validate_new_clone_provenance(&NewCloneProvenance {
                dest: &format!("/{}", "x".repeat(4096)),
                ..new("/ws/r", 1)
            })
            .is_err()
        );
        assert!(
            validate_new_clone_provenance(&NewCloneProvenance {
                clone_pid: 0,
                ..new("/ws/r", 1)
            })
            .is_err()
        );
        assert!(
            validate_new_clone_provenance(&NewCloneProvenance {
                canonical_origin: "https://example.com/o/r@v1",
                ..new("/ws/r", 1)
            })
            .is_ok()
        );
        let db = Db::open_memory().unwrap();
        assert!(
            db.begin_clone_provenance(
                &NewCloneProvenance {
                    canonical_origin: "https://user:pw@example.com/o/r",
                    ..new("/ws/r", 1)
                },
                &|_| false
            )
            .is_err()
        );
        assert!(db.recent_clone_provenance(10).unwrap().is_empty());
    }

    #[test]
    fn begin_prunes_to_the_row_cap_keeping_the_newest() {
        let db = Db::open_memory().unwrap();
        for index in 0..MAX_CLONE_PROVENANCE_ROWS {
            let dest = format!("/ws/r{index}");
            assert!(
                db.begin_clone_provenance(&new(&dest, 7), &|_| false)
                    .unwrap()
            );
            assert!(
                db.finish_clone_provenance(dest.as_str(), 7, CloneProvenanceState::Complete)
                    .unwrap()
            );
        }
        db.conn()
            .execute(
                "UPDATE workspace_clone_provenance SET started_at = rowid",
                [],
            )
            .unwrap();
        assert!(
            db.begin_clone_provenance(&new("/ws/new", 8), &|_| false)
                .unwrap()
        );
        let count: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM workspace_clone_provenance",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, MAX_CLONE_PROVENANCE_ROWS);
        assert!(db.clone_provenance("/ws/new").unwrap().is_some());
        let oldest: Option<String> = db
            .conn()
            .query_row(
                "SELECT dest FROM workspace_clone_provenance ORDER BY started_at ASC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        assert!(db.clone_provenance("/ws/r0").unwrap().is_none());
        assert_ne!(oldest.as_deref(), Some("/ws/r0"));
    }

    #[test]
    fn prune_never_evicts_the_fresh_row_or_live_clones_under_clock_skew() {
        // THE-3453: with MAX rows stamped in the future (clock stepped back,
        // or a fast-clocked host wrote them), the just-inserted row sorts
        // oldest. The prune must not evict it or another 'cloning' row, even
        // when the owner PID probe says that owner is dead.
        let db = Db::open_memory().unwrap();
        let root = std::env::temp_dir().join("thegn-clone-provenance-prune");
        let live = root.join("live").to_string_lossy().into_owned();
        let stale = root.join("stale").to_string_lossy().into_owned();
        let alive = |pid: u32| pid == 5;
        for (dest, pid) in [(&live, 5), (&stale, 6)] {
            assert!(
                db.begin_clone_provenance(&new(dest.as_str(), pid), &alive)
                    .unwrap()
            );
        }
        db.conn()
            .execute("UPDATE workspace_clone_provenance SET started_at = 1", [])
            .unwrap();
        for index in 0..MAX_CLONE_PROVENANCE_ROWS {
            let dest = root
                .join(format!("f{index}"))
                .to_string_lossy()
                .into_owned();
            assert!(
                db.begin_clone_provenance(&new(dest.as_str(), 7), &alive)
                    .unwrap()
            );
            assert!(
                db.finish_clone_provenance(&dest, 7, CloneProvenanceState::Complete)
                    .unwrap()
            );
        }
        db.conn()
            .execute(
                "UPDATE workspace_clone_provenance
                 SET started_at = 4102444800 + rowid WHERE state = 'complete'",
                [],
            )
            .unwrap();
        let new_dest = root.join("new").to_string_lossy().into_owned();
        assert!(
            db.begin_clone_provenance(&new(new_dest.as_str(), 8), &alive)
                .unwrap()
        );
        assert!(
            db.clone_provenance(new_dest.as_str()).unwrap().is_some(),
            "the freshly begun row survives its own prune"
        );
        assert!(
            db.clone_provenance(live.as_str()).unwrap().is_some(),
            "another live process's clone is not evicted"
        );
        assert!(
            db.clone_provenance(stale.as_str()).unwrap().is_some(),
            "a cloning row survives a false-negative owner PID probe"
        );
        assert!(
            db.finish_clone_provenance(new_dest.as_str(), 8, CloneProvenanceState::Complete)
                .unwrap()
        );
        assert!(
            db.finish_clone_provenance(live.as_str(), 5, CloneProvenanceState::Complete)
                .unwrap()
        );
        assert!(
            db.finish_clone_provenance(stale.as_str(), 6, CloneProvenanceState::Complete)
                .unwrap(),
            "a retained cloning row can still be finalized"
        );
    }

    #[test]
    fn recent_is_newest_first_and_clamps_the_limit() {
        let db = Db::open_memory().unwrap();
        for dest in ["/ws/10", "/ws/30", "/ws/20"] {
            db.begin_clone_provenance(&new(dest, 7), &|_| false)
                .unwrap();
        }
        db.conn()
            .execute(
                "UPDATE workspace_clone_provenance SET started_at = CASE dest
                     WHEN '/ws/10' THEN 10 WHEN '/ws/30' THEN 30 ELSE 20 END",
                [],
            )
            .unwrap();
        let recent = db.recent_clone_provenance(10).unwrap();
        assert_eq!(
            recent
                .iter()
                .map(|row| row.dest.as_str())
                .collect::<Vec<_>>(),
            ["/ws/30", "/ws/20", "/ws/10"]
        );
        assert_eq!(db.recent_clone_provenance(2).unwrap().len(), 2);
        assert_eq!(db.recent_clone_provenance(0).unwrap().len(), 1);
        assert_eq!(db.recent_clone_provenance(-5).unwrap().len(), 1);
        assert_eq!(db.recent_clone_provenance(i64::MAX).unwrap().len(), 3);
    }

    #[test]
    fn classify_covers_every_state_and_observation() {
        let row = CloneProvenance {
            dest: "/ws/r".into(),
            canonical_origin: "https://example.com/o/r".into(),
            label: "r".into(),
            state: CloneProvenanceState::Complete,
            clone_pid: Some(11),
            thegn_version: "0.1.0-test".into(),
            started_at: 1,
            validated_at: Some(2),
        };
        assert_eq!(
            classify_clone_provenance(&row, false, None, false),
            ProvenanceStatus::Missing
        );
        assert_eq!(
            classify_clone_provenance(&row, true, None, false),
            ProvenanceStatus::Unverifiable
        );
        assert_eq!(
            classify_clone_provenance(&row, true, Some("https://example.com/o/r"), false),
            ProvenanceStatus::Verified
        );
        assert_eq!(
            classify_clone_provenance(&row, true, Some("https://other.example/o/r"), false),
            ProvenanceStatus::OriginChanged
        );
        let cloning = CloneProvenance {
            state: CloneProvenanceState::Cloning,
            ..row.clone()
        };
        assert_eq!(
            classify_clone_provenance(&cloning, true, None, true),
            ProvenanceStatus::Cloning
        );
        assert_eq!(
            classify_clone_provenance(&cloning, true, None, false),
            ProvenanceStatus::Interrupted
        );
        let abandoned = CloneProvenance {
            state: CloneProvenanceState::Abandoned,
            ..row
        };
        assert_eq!(
            classify_clone_provenance(&abandoned, false, None, true),
            ProvenanceStatus::Abandoned
        );
        assert_eq!(
            [
                ProvenanceStatus::Verified,
                ProvenanceStatus::OriginChanged,
                ProvenanceStatus::Missing,
                ProvenanceStatus::Unverifiable,
                ProvenanceStatus::Cloning,
                ProvenanceStatus::Interrupted,
                ProvenanceStatus::Abandoned,
            ]
            .map(ProvenanceStatus::as_str),
            [
                "verified",
                "origin-changed",
                "missing",
                "unverifiable",
                "cloning",
                "interrupted",
                "abandoned"
            ]
        );
    }

    #[test]
    fn state_round_trips_through_its_text_form() {
        for state in [
            CloneProvenanceState::Cloning,
            CloneProvenanceState::Complete,
            CloneProvenanceState::Abandoned,
        ] {
            assert_eq!(CloneProvenanceState::parse(state.as_str()), Some(state));
        }
        assert_eq!(CloneProvenanceState::parse("bogus"), None);
        assert_eq!(CloneProvenanceState::parse(""), None);
        assert_eq!(CloneProvenanceState::parse("Complete"), None);

        let db = Db::open_memory().unwrap();
        db.conn()
            .execute_batch(
                "PRAGMA ignore_check_constraints=ON;
                 INSERT INTO workspace_clone_provenance
                    (dest, canonical_origin, label, state, thegn_version, started_at)
                 VALUES ('/ws/bad', 'https://example.com/o/r', 'r', 'bogus', '0', 1);",
            )
            .unwrap();
        let error = db.clone_provenance("/ws/bad").unwrap_err();
        assert!(error.to_string().contains("/ws/bad"));
    }

    #[test]
    fn abandon_dead_marks_only_dead_or_pidless_cloning_rows() {
        let db = Db::open_memory().unwrap();
        assert!(
            db.begin_clone_provenance(&new("/ws/dead", 11), &|_| false)
                .unwrap()
        );
        assert!(
            db.begin_clone_provenance(&new("/ws/alive", 22), &|_| false)
                .unwrap()
        );
        db.conn()
            .execute(
                "INSERT INTO workspace_clone_provenance
                    (dest, canonical_origin, label, state, thegn_version, started_at)
                 VALUES ('/ws/nopid','https://example.com/o/r','r','cloning','0',1)",
                [],
            )
            .unwrap();

        assert_eq!(
            db.abandon_dead_clone_provenance(999, &|pid| pid == 22)
                .unwrap(),
            2
        );
        for dest in ["/ws/dead", "/ws/nopid"] {
            let row = db.clone_provenance(dest).unwrap().unwrap();
            assert_eq!(row.state, CloneProvenanceState::Abandoned);
            assert_eq!(row.validated_at, None);
        }
        let alive = db.clone_provenance("/ws/alive").unwrap().unwrap();
        assert_eq!(alive.state, CloneProvenanceState::Cloning);
        assert_eq!(alive.clone_pid, Some(22));
    }

    #[test]
    fn abandon_dead_never_touches_own_live_or_terminal_rows() {
        let db = Db::open_memory().unwrap();
        assert!(
            db.begin_clone_provenance(&new("/ws/own", 5), &|_| false)
                .unwrap()
        );
        assert!(
            db.begin_clone_provenance(&new("/ws/complete", 8), &|_| false)
                .unwrap()
        );
        db.finish_clone_provenance("/ws/complete", 8, CloneProvenanceState::Complete)
            .unwrap();
        assert!(
            db.begin_clone_provenance(&new("/ws/abandoned", 9), &|_| false)
                .unwrap()
        );
        db.finish_clone_provenance("/ws/abandoned", 9, CloneProvenanceState::Abandoned)
            .unwrap();
        let before = ["/ws/own", "/ws/complete", "/ws/abandoned"]
            .map(|dest| db.clone_provenance(dest).unwrap().unwrap());

        assert_eq!(db.abandon_dead_clone_provenance(5, &|_| false).unwrap(), 0);
        for (dest, before) in ["/ws/own", "/ws/complete", "/ws/abandoned"]
            .into_iter()
            .zip(before)
        {
            let after = db.clone_provenance(dest).unwrap().unwrap();
            assert_eq!(after.state, before.state);
            assert_eq!(after.validated_at, before.validated_at);
        }
        assert!(
            db.clone_provenance("/ws/complete")
                .unwrap()
                .unwrap()
                .validated_at
                .is_some()
        );
    }

    #[test]
    fn begin_holds_the_write_lock_across_its_read_and_takeover() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clone-provenance.sqlite");
        let dest = dir.path().join("r").to_string_lossy().into_owned();
        let db = Db::open_at(&path).unwrap();
        assert!(
            db.begin_clone_provenance(&new(&dest, 11), &|_| false)
                .unwrap()
        );
        let other = rusqlite::Connection::open(&path).unwrap();
        other.busy_timeout(std::time::Duration::ZERO).unwrap();
        let took_over = db
            .begin_clone_provenance(&new(&dest, 22), &|pid| {
                assert_eq!(pid, 11);
                let other_write = other.execute(
                    "UPDATE workspace_clone_provenance SET label='moved' WHERE dest=?1",
                    [dest.as_str()],
                );
                let busy = matches!(
                    &other_write,
                    Err(rusqlite::Error::SqliteFailure(code, _))
                        if code.code == rusqlite::ErrorCode::DatabaseBusy
                );
                assert!(
                    busy,
                    "the row check and takeover must already hold the write lock: {other_write:?}"
                );
                false
            })
            .unwrap();
        assert!(took_over);
        let row = db.clone_provenance(&dest).unwrap().unwrap();
        assert_eq!(row.clone_pid, Some(22));
        assert_eq!(row.label, "r");
    }

    #[test]
    fn abandon_dead_holds_the_write_lock_across_its_read_and_updates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clone-provenance.sqlite");
        let dest = dir.path().join("dead").to_string_lossy().into_owned();
        let db = Db::open_at(&path).unwrap();
        assert!(
            db.begin_clone_provenance(&new(&dest, 11), &|_| false)
                .unwrap()
        );
        let other = rusqlite::Connection::open(&path).unwrap();
        other.busy_timeout(std::time::Duration::ZERO).unwrap();
        let changed = db
            .abandon_dead_clone_provenance(999, &|pid| {
                assert_eq!(pid, 11);
                let other_write = other.execute(
                    "UPDATE workspace_clone_provenance SET label='moved' WHERE dest=?1",
                    [dest.as_str()],
                );
                let busy = matches!(
                    &other_write,
                    Err(rusqlite::Error::SqliteFailure(code, _))
                        if code.code == rusqlite::ErrorCode::DatabaseBusy
                );
                assert!(
                    busy,
                    "reconciliation must already hold the write lock: {other_write:?}"
                );
                false
            })
            .unwrap();
        assert_eq!(changed, 1);
        let row = db.clone_provenance(&dest).unwrap().unwrap();
        assert_eq!(row.state, CloneProvenanceState::Abandoned);
    }

    #[test]
    fn abandon_dead_is_idempotent_and_a_later_begin_still_works() {
        let db = Db::open_memory().unwrap();
        assert!(
            db.begin_clone_provenance(&new("/ws/dead", 11), &|_| false)
                .unwrap()
        );
        assert_eq!(
            db.abandon_dead_clone_provenance(999, &|_| false).unwrap(),
            1
        );
        assert_eq!(
            db.abandon_dead_clone_provenance(999, &|_| false).unwrap(),
            0
        );
        assert!(
            db.begin_clone_provenance(&new("/ws/dead", 33), &|_| false)
                .unwrap()
        );
        let row = db.clone_provenance("/ws/dead").unwrap().unwrap();
        assert_eq!(row.state, CloneProvenanceState::Cloning);
        assert_eq!(row.clone_pid, Some(33));
    }
}
