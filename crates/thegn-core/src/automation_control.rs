//! The automation kill switch (THE-2192): a durable pause flag.
//!
//! Stored as the `ui_state` row (`automation`, `paused`), following the
//! executor's `automation_merge_origin` precedent, so it needs no schema and
//! survives restarts. The runtime reads it per event before admission; a
//! paused event is audited as `SkipReason::Paused` and nothing executes.
//! `automations.pause` sets it (a Lead may); `automations.resume` (Admin,
//! never MCP) clears it.

use anyhow::Result;

use crate::store::WorkspaceStore;

/// `ui_state` scope of the automation control rows.
pub const SCOPE: &str = "automation";
/// `ui_state` key of the pause flag; present (value `"1"`) means paused.
pub const PAUSED_KEY: &str = "paused";

/// Whether the runtime is paused. A read error counts as NOT paused (with a
/// warning): the flag is a brake the operator set deliberately, and a broken
/// read must not silently turn every rule off.
pub fn paused(store: &dyn WorkspaceStore) -> bool {
    match store.get_ui_state(SCOPE, PAUSED_KEY) {
        Ok(value) => value.is_some_and(|value| value == "1"),
        Err(error) => {
            tracing::warn!(
                target: "thegn::automation",
                %error,
                "could not read the automation pause flag; treating as not paused"
            );
            false
        }
    }
}

/// The pause flag with read errors surfaced; b155 callers treat an error as paused.
pub fn paused_strict(store: &dyn WorkspaceStore) -> Result<bool> {
    Ok(store
        .get_ui_state(SCOPE, PAUSED_KEY)?
        .is_some_and(|v| v == "1"))
}

/// The pause flag for a decision that may spawn, advance, land or wake:
/// an unreadable flag reads as PAUSED (with a warning). Every b155 decision
/// site uses this; [`paused`] (fail-open) is only for display.
pub fn paused_fail_closed(store: &dyn WorkspaceStore) -> bool {
    paused_strict(store).unwrap_or_else(|error| {
        tracing::warn!(
            target: "thegn::automation",
            %error,
            "could not read the automation pause flag; treating as paused"
        );
        true
    })
}

/// `automations.halt` (Admin; HTTP + CLI; b155 6f): kill every live
/// automation-started or Lead-opened session unless `keep_sessions`.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct HaltRequest {
    #[serde(default)]
    pub keep_sessions: bool,
}

/// Reply from `automations.pause` and `automations.resume`.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
pub struct AutomationsPauseReply {
    pub paused: bool,
}

/// Reply from `automations.halt`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct HaltReply {
    pub paused: bool,
    /// Session ids killed, sorted.
    pub killed: Vec<String>,
    /// Session ids that could not be killed and may still run, sorted. Omitted
    /// when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kill_failed: Vec<String>,
    /// In-flight executor validations cancelled.
    pub validations_cancelled: usize,
    /// Sessions skipped because of `keep_sessions`.
    pub kept_sessions: bool,
    pub headless_lead_turn: String,
    /// Omitted when false.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub lanes_unreadable: bool,
}

/// Request to start a merge queue drain for a worktree.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MergeDrainRequest {
    pub worktree: String,
}

/// Result of starting a merge queue drain.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct MergeDrainReply {
    pub started: bool,
    pub repo: String,
    pub pid: u32,
}

/// Empty request body for the automation pause verbs.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct AutomationsPauseRequest {}


/// Set or clear the pause flag.
pub fn set_paused(store: &dyn WorkspaceStore, paused: bool) -> Result<()> {
    if paused {
        store.set_ui_state(SCOPE, PAUSED_KEY, "1")
    } else {
        store.del_ui_state(SCOPE, PAUSED_KEY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halt_body_is_strict_and_defaults_to_killing() {
        let empty: HaltRequest = serde_json::from_str("{}").unwrap();
        assert!(!empty.keep_sessions);
        let keep: HaltRequest = serde_json::from_str(r#"{"keep_sessions":true}"#).unwrap();
        assert!(keep.keep_sessions);
        assert!(serde_json::from_str::<HaltRequest>(r#"{"all":true}"#).is_err());
    }

    #[test]
    fn pause_flag_round_trips_and_defaults_off() {
        let db = crate::db::Db::open_memory().unwrap();
        assert!(!paused(&db));
        set_paused(&db, true).unwrap();
        assert!(paused(&db));
        set_paused(&db, true).unwrap();
        assert!(paused(&db));
        set_paused(&db, false).unwrap();
        assert!(!paused(&db));
        set_paused(&db, false).unwrap();
        assert!(!paused(&db));
    }

    #[test]
    fn paused_fail_closed_reads_an_unreadable_flag_as_paused() {
        let db = crate::db::Db::open_memory().unwrap();
        assert!(!paused_fail_closed(&db));
        set_paused(&db, true).unwrap();
        assert!(paused_fail_closed(&db));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pause.sqlite");
        let broken = crate::db::Db::open_at(&path).unwrap();
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch("DROP TABLE ui_state")
            .unwrap();
        assert!(!paused(&broken), "display read stays fail-open");
        assert!(paused_fail_closed(&broken), "decision read fails closed");
    }

    #[test]
    fn strict_pause_flag_defaults_off_and_reads_set() {
        let db = crate::db::Db::open_memory().unwrap();
        assert!(!paused_strict(&db).unwrap());
        set_paused(&db, true).unwrap();
        assert!(paused_strict(&db).unwrap());
    }

    #[test]
    fn only_the_canonical_value_pauses() {
        let db = crate::db::Db::open_memory().unwrap();
        db.set_ui_state(SCOPE, PAUSED_KEY, "0").unwrap();
        assert!(!paused(&db));
    }
}
