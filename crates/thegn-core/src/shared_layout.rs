//! Pure binding and optimistic-update checks for daemon-owned pane layouts.

use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Component, Path},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutSeed {
    pub session_id: String,
    pub workspace: String,
    pub panes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LayoutBinding {
    pub session_id: String,
    pub workspace: String,
    pub owner: String,
    pub epoch: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LayoutSnapshot {
    pub binding: LayoutBinding,
    pub sequence: u64,
    pub panes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LayoutUpdate {
    pub session_id: String,
    pub expected_epoch: String,
    pub expected_sequence: u64,
    pub panes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutError {
    Invalid(String),
    NotOwner,
    Expired,
    Stale,
}

impl std::fmt::Display for LayoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(s) => write!(f, "invalid shared layout: {s}"),
            Self::NotOwner => f.write_str("shared layout owner is not authenticated"),
            Self::Expired => f.write_str("shared layout binding has expired"),
            Self::Stale => f.write_str("shared layout update is stale"),
        }
    }
}

pub fn resolve(
    seed: LayoutSeed,
    owner: &str,
    epoch: &str,
    registered: &str,
    roster: &BTreeMap<String, String>,
) -> Result<LayoutSnapshot, LayoutError> {
    validate(&seed, owner, epoch, registered, roster)?;
    Ok(LayoutSnapshot {
        binding: LayoutBinding {
            session_id: seed.session_id,
            workspace: seed.workspace,
            owner: owner.into(),
            epoch: epoch.into(),
        },
        sequence: 0,
        panes: seed.panes,
    })
}

pub fn read(
    snapshot: &LayoutSnapshot,
    owner: &str,
    admin: bool,
    live: bool,
    registered: Option<&str>,
) -> Result<LayoutSnapshot, LayoutError> {
    check(snapshot, owner, admin, live, registered)?;
    Ok(snapshot.clone())
}

pub fn apply(
    mut snapshot: LayoutSnapshot,
    update: LayoutUpdate,
    owner: &str,
    admin: bool,
    live: bool,
    registered: Option<&str>,
    roster: &BTreeMap<String, String>,
) -> Result<LayoutSnapshot, LayoutError> {
    check(&snapshot, owner, admin, live, registered)?;
    if update.session_id != snapshot.binding.session_id
        || update.expected_epoch != snapshot.binding.epoch
        || update.expected_sequence != snapshot.sequence
    {
        return Err(LayoutError::Stale);
    }
    let seed = LayoutSeed {
        session_id: update.session_id,
        workspace: snapshot.binding.workspace.clone(),
        panes: update.panes,
    };
    validate(
        &seed,
        &snapshot.binding.owner,
        &snapshot.binding.epoch,
        &snapshot.binding.workspace,
        roster,
    )?;
    snapshot.panes = seed.panes;
    snapshot.sequence = snapshot
        .sequence
        .checked_add(1)
        .ok_or_else(|| LayoutError::Invalid("layout sequence exhausted".into()))?;
    Ok(snapshot)
}

fn check(
    snapshot: &LayoutSnapshot,
    owner: &str,
    admin: bool,
    live: bool,
    registered: Option<&str>,
) -> Result<(), LayoutError> {
    if !live || registered != Some(snapshot.binding.workspace.as_str()) {
        return Err(LayoutError::Expired);
    }
    if !admin && owner != snapshot.binding.owner {
        return Err(LayoutError::NotOwner);
    }
    pane_ids_ok(&snapshot.panes)
}

fn validate(
    seed: &LayoutSeed,
    owner: &str,
    epoch: &str,
    registered: &str,
    roster: &BTreeMap<String, String>,
) -> Result<(), LayoutError> {
    if seed.session_id.is_empty() || seed.session_id.len() > 256 {
        return Err(LayoutError::Invalid(
            "session identity is empty or too long".into(),
        ));
    }
    if owner.is_empty()
        || epoch.is_empty()
        || !valid_path(&seed.workspace)
        || seed.workspace != registered
        || !valid_path(registered)
    {
        return Err(LayoutError::Invalid(
            "seed workspace is not the registered path".into(),
        ));
    }
    if roster.get(&seed.session_id) != Some(&seed.workspace) {
        return Err(LayoutError::Invalid(
            "seed root is not in the live pane roster".into(),
        ));
    }
    panes_ok(&seed.panes, &seed.workspace, roster)
}

fn panes_ok(
    panes: &[String],
    workspace: &str,
    roster: &BTreeMap<String, String>,
) -> Result<(), LayoutError> {
    pane_ids_ok(panes)?;
    for pane in panes {
        if roster.get(pane).is_none_or(|path| path != workspace) {
            return Err(LayoutError::Invalid(format!(
                "pane {pane} is not in the bound workspace"
            )));
        }
    }
    Ok(())
}

fn pane_ids_ok(panes: &[String]) -> Result<(), LayoutError> {
    if panes.is_empty() || panes.len() > 256 {
        return Err(LayoutError::Invalid(
            "pane roster size is out of bounds".into(),
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    for pane in panes {
        if pane.is_empty() || pane.len() > 256 || !seen.insert(pane.as_str()) {
            return Err(LayoutError::Invalid(
                "pane identity is empty, duplicate, or too long".into(),
            ));
        }
    }
    Ok(())
}

fn valid_path(path: &str) -> bool {
    let path = Path::new(path);
    path.is_absolute()
        && !path
            .components()
            .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (LayoutSeed, BTreeMap<String, String>) {
        let w = std::env::temp_dir()
            .join("tg-layout-fixture")
            .display()
            .to_string();
        let r = BTreeMap::from([("root".into(), w.clone()), ("peer".into(), w.clone())]);
        (
            LayoutSeed {
                session_id: "root".into(),
                workspace: w,
                panes: vec!["root".into(), "peer".into()],
            },
            r,
        )
    }
    #[test]
    fn ownership_fixture_rejects_a_different_authenticated_owner() {
        let (seed, roster) = fixture();
        let workspace = seed.workspace.clone();
        let a = resolve(seed, "owner-a", "epoch-a", workspace.as_str(), &roster).unwrap();
        assert_eq!(
            read(&a, "owner-b", false, true, Some(workspace.as_str())),
            Err(LayoutError::NotOwner)
        );
    }
    #[test]
    fn expired_binding_is_not_readable_after_registration_changes() {
        let (seed, roster) = fixture();
        let workspace = seed.workspace.clone();
        let a = resolve(seed, "owner", "epoch", workspace.as_str(), &roster).unwrap();
        assert_eq!(
            read(&a, "owner", false, false, Some(workspace.as_str())),
            Err(LayoutError::Expired)
        );
    }
    #[test]
    fn stale_update_does_not_change_the_snapshot() {
        let (seed, roster) = fixture();
        let workspace = seed.workspace.clone();
        let a = resolve(seed, "owner", "epoch", workspace.as_str(), &roster).unwrap();
        let u = LayoutUpdate {
            session_id: "root".into(),
            expected_epoch: "old".into(),
            expected_sequence: 0,
            panes: vec!["root".into()],
        };
        assert_eq!(
            apply(
                a.clone(),
                u,
                "owner",
                false,
                true,
                Some(workspace.as_str()),
                &roster
            ),
            Err(LayoutError::Stale)
        );
        assert_eq!(
            read(&a, "owner", false, true, Some(workspace.as_str()))
                .unwrap()
                .sequence,
            0
        );
    }

    #[test]
    fn stored_layout_survives_pane_exit_and_update_can_remove_the_dead_pane() {
        let (seed, mut roster) = fixture();
        let workspace = seed.workspace.clone();
        let snapshot = resolve(seed, "owner", "epoch", workspace.as_str(), &roster).unwrap();
        roster.remove("peer");

        let read_snapshot = read(
            &snapshot,
            "owner",
            false,
            true,
            Some(workspace.as_str()),
        )
        .unwrap();
        assert_eq!(
            read_snapshot.panes,
            vec!["root".to_string(), "peer".to_string()]
        );
        assert!(matches!(
            apply(
                snapshot.clone(),
                LayoutUpdate {
                    session_id: "root".into(),
                    expected_epoch: "epoch".into(),
                    expected_sequence: 0,
                    panes: vec!["root".into(), "peer".into()],
                },
                "owner",
                false,
                true,
                Some(workspace.as_str()),
                &roster,
            ),
            Err(LayoutError::Invalid(_))
        ));
        let updated = apply(
            snapshot,
            LayoutUpdate {
                session_id: "root".into(),
                expected_epoch: "epoch".into(),
                expected_sequence: 0,
                panes: vec!["root".into()],
            },
            "owner",
            false,
            true,
            Some(workspace.as_str()),
            &roster,
        )
        .unwrap();
        assert_eq!(updated.panes, vec!["root".to_string()]);
    }
}
