//! The client-preferences leg of `thegn session move`.
//!
//! A worktree's sidebar pins and collapse marks are presentation state of the
//! *seat* and live in that profile's `client-prefs.json`, not in its workspace
//! database (add-native-client, client preferences store). The database leg of
//! the move therefore cannot see them; this leg carries the matching entries
//! across the same two profiles and follows the database leg's ordering:
//!
//! 1. before any write, read both documents and decide ([`plan`]);
//! 2. after the target database commit is confirmed and before the source is
//!    cleaned up, merge the entries into the target document ([`PrefsLeg::carry`]);
//!    a failure here leaves the source intact, so the move is retryable and the
//!    merge idempotent (sets and an order-preserving pin list);
//! 3. after the source cleanup, drop the entries from the source document
//!    ([`PrefsLeg::release`]); a failure here is a warning, since the entries
//!    belong to a worktree the source no longer has.
//!
//! The database `ui_state` rows are the legacy store of the same state. A
//! profile whose document already imported them (`migrated` contains
//! `sidebar`) treats them as dead and the database leg ignores them, so stale
//! rows can neither be copied nor refuse a move; a profile that has never
//! started since the store changed still has live rows there and keeps the
//! database leg.

use anyhow::{Context, Result, bail};
use serde::Serialize;
use thegn_core::session_migration::sidebar_key_matches;
use thegn_ui_core::prefs::{ClientPrefs, PrefsStore};

use crate::client_prefs::FileStore;

/// The migration group whose import retires the database rows.
const SIDEBAR_GROUP: &str = "sidebar";

/// What this leg reports in the move's audit.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub(super) struct PrefsAudit {
    /// `nothing_to_carry`, `planned` (dry run), `carried` or `skipped`.
    pub status: String,
    pub pins: usize,
    pub collapsed: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

impl PrefsAudit {
    pub(super) fn nothing() -> Self {
        Self {
            status: "nothing_to_carry".into(),
            pins: 0,
            collapsed: 0,
            warning: None,
        }
    }
}

/// One side of the move: its document, or why it could not be read.
pub(super) struct Side {
    store: FileStore,
    prefs: Option<ClientPrefs>,
    error: Option<String>,
}

impl Side {
    /// Read the document without writing anything (a missing file is a
    /// profile that never saved preferences, not an error).
    pub(super) fn read(store: FileStore) -> Self {
        match store.load() {
            Ok(prefs) => Self {
                store,
                prefs,
                error: None,
            },
            Err(error) => Self {
                store,
                prefs: None,
                error: Some(error.to_string()),
            },
        }
    }

    /// The entries to carry for the moved worktree's groups; `None` when the
    /// document could not be read or does not exist.
    pub(super) fn selection(&self, groups: &[String]) -> Option<Selection> {
        self.prefs
            .as_ref()
            .map(|prefs| Selection::select(prefs, groups))
    }

    /// Whether the document already imported the legacy sidebar rows, so the
    /// database copies are dead.
    pub(super) fn sidebar_migrated(&self) -> bool {
        self.prefs
            .as_ref()
            .is_some_and(|prefs| prefs.is_migrated(SIDEBAR_GROUP))
    }
}

/// The sidebar entries that belong to the moved worktree's groups.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Selection {
    collapsed: Vec<String>,
    /// In the order the user pinned them.
    pins: Vec<String>,
}

impl Selection {
    /// The collapse marks and pins at or under any of `groups`, matched on
    /// whole path segments (`api` takes `api/feature`, never `api-v2`).
    pub(super) fn select(prefs: &ClientPrefs, groups: &[String]) -> Self {
        let under = |kind: &str, key: &str| {
            let prefixed = format!("{kind}:{key}");
            groups
                .iter()
                .any(|group| sidebar_key_matches(&prefixed, kind, group))
        };
        Self {
            collapsed: prefs
                .sidebar
                .collapsed
                .iter()
                .filter(|key| under("collapse", key))
                .cloned()
                .collect(),
            pins: prefs
                .sidebar
                .pins
                .iter()
                .filter(|key| under("pin", key))
                .cloned()
                .collect(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.collapsed.is_empty() && self.pins.is_empty()
    }

    /// Add every selected entry to `target`. Idempotent. Fails (changing
    /// nothing the caller would save) when a bound refused an entry.
    pub(super) fn merge_into(&self, target: &mut ClientPrefs) -> Result<()> {
        for key in &self.collapsed {
            target.sidebar.set_key(&format!("collapse:{key}"), "1");
        }
        for key in &self.pins {
            target.sidebar.set_key(&format!("pin:{key}"), "1");
        }
        let kept = self
            .collapsed
            .iter()
            .all(|key| target.sidebar.collapsed.contains(key))
            && self
                .pins
                .iter()
                .all(|key| target.sidebar.pins.contains(key));
        if !kept {
            bail!("the target profile's sidebar preferences are full");
        }
        Ok(())
    }

    /// Drop every selected entry from `source`.
    pub(super) fn remove_from(&self, source: &mut ClientPrefs) {
        for key in &self.collapsed {
            source.sidebar.clear_key(&format!("collapse:{key}"));
        }
        for key in &self.pins {
            source.sidebar.clear_key(&format!("pin:{key}"));
        }
    }
}

/// What the leg will do.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Plan {
    Nothing,
    Carry,
    /// Leave both documents alone and say why.
    Skip(String),
}

/// Decide the leg from what was read. Pure.
pub(super) fn plan(
    selection: &Selection,
    source: &Side,
    target: &Side,
    target_running: bool,
) -> Plan {
    if let Some(error) = &source.error {
        return Plan::Skip(format!(
            "source client preferences were not carried: {error}"
        ));
    }
    if selection.is_empty() {
        return Plan::Nothing;
    }
    if let Some(error) = &target.error {
        return Plan::Skip(format!(
            "target client preferences were not carried: {error}"
        ));
    }
    if target_running {
        // A running instance holds its document in memory and rewrites the
        // whole file on its next change, which would erase what is merged
        // here; its sidebar also read the document at startup.
        return Plan::Skip(
            "target profile has a running instance; sidebar pins and collapse marks were not carried (they stay in the source profile)"
                .into(),
        );
    }
    Plan::Carry
}

/// The decided leg, ready to run its two writes.
pub(super) struct PrefsLeg {
    plan: Plan,
    selection: Selection,
    source: FileStore,
    target: FileStore,
}

impl PrefsLeg {
    pub(super) fn new(plan: Plan, selection: Selection, source: Side, target: Side) -> Self {
        Self {
            plan,
            selection,
            source: source.store,
            target: target.store,
        }
    }

    /// The audit as it stands before any write (a dry run reports this).
    pub(super) fn audit(&self) -> PrefsAudit {
        let counts = |status: &str, warning: Option<String>| PrefsAudit {
            status: status.into(),
            pins: self.selection.pins.len(),
            collapsed: self.selection.collapsed.len(),
            warning,
        };
        match &self.plan {
            Plan::Nothing => PrefsAudit::nothing(),
            Plan::Carry => counts("planned", None),
            Plan::Skip(why) => counts("skipped", Some(why.clone())),
        }
    }

    /// Merge into the target document (step 2). Called between target
    /// confirmation and source cleanup.
    pub(super) fn carry(&self, audit: &mut PrefsAudit) -> Result<()> {
        if self.plan != Plan::Carry {
            return Ok(());
        }
        let mut prefs = self
            .target
            .load()
            .context("read target client preferences")?
            .unwrap_or_default();
        self.selection.merge_into(&mut prefs)?;
        self.target
            .save(&prefs)
            .context("write target client preferences")?;
        audit.status = "carried".into();
        Ok(())
    }

    /// Remove from the source document (step 3). Never fails the move.
    pub(super) fn release(&self, audit: &mut PrefsAudit) {
        if self.plan != Plan::Carry {
            return;
        }
        let result = self
            .source
            .load()
            .map_err(anyhow::Error::from)
            .and_then(|prefs| {
                let Some(mut prefs) = prefs else {
                    return Ok(());
                };
                self.selection.remove_from(&mut prefs);
                self.source.save(&prefs).map_err(anyhow::Error::from)
            });
        if let Err(error) = result {
            audit.warning = Some(format!(
                "the moved sidebar entries could not be removed from the source profile: {error}"
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn groups(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| (*n).to_string()).collect()
    }

    fn source_prefs() -> ClientPrefs {
        let mut prefs = ClientPrefs::default();
        for (key, value) in [
            ("collapse:api", "1"),
            ("collapse:api/feature", "1"),
            ("collapse:api-v2", "1"),
            ("pin:other", "1"),
            ("pin:api", "1"),
            ("pin:api/feature", "1"),
            ("pin:api-v2", "1"),
            ("sidebar_cols", "44"),
        ] {
            prefs.sidebar.set_key(key, value);
        }
        prefs.mark_migrated(SIDEBAR_GROUP);
        prefs
    }

    fn store_with(prefs: Option<&ClientPrefs>) -> (tempfile::TempDir, FileStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::in_dir(dir.path().join("thegn"));
        if let Some(prefs) = prefs {
            store.save(prefs).unwrap();
        }
        (dir, store)
    }

    #[test]
    fn selection_matches_whole_segments_only() {
        let selection = Selection::select(&source_prefs(), &groups(&["api"]));
        // Exact group names only (main's `sidebar_key_matches`): `api/feature`
        // is its own group, not a child of `api`.
        assert_eq!(selection.collapsed, ["api"]);
        assert_eq!(selection.pins, ["api"]);
        assert!(Selection::select(&source_prefs(), &groups(&["zzz"])).is_empty());
        assert!(Selection::select(&source_prefs(), &[]).is_empty());
    }

    #[test]
    fn merge_is_idempotent_keeps_target_state_and_pin_order() {
        let selection = Selection::select(&source_prefs(), &groups(&["api"]));
        let mut target = ClientPrefs::default();
        target.sidebar.set_key("pin:mine", "1");
        target.sidebar.set_key("collapse:api", "1");
        selection.merge_into(&mut target).unwrap();
        let once = target.clone();
        selection.merge_into(&mut target).unwrap();
        assert_eq!(target, once);
        assert_eq!(target.sidebar.pins, ["mine", "api"]);
        assert!(!target.sidebar.collapsed.contains("api/feature"));
    }

    #[test]
    fn a_full_target_refuses_rather_than_dropping_a_pin() {
        let selection = Selection::select(&source_prefs(), &groups(&["api"]));
        let mut target = ClientPrefs::default();
        for i in 0..thegn_ui_core::prefs::MAX_KEYS {
            target.sidebar.set_key(&format!("pin:p{i}"), "1");
        }
        assert!(selection.merge_into(&mut target).is_err());
    }

    #[test]
    fn plan_table() {
        let selection = Selection::select(&source_prefs(), &groups(&["api"]));
        let none = Selection::default();
        let (_a, good_source) = store_with(Some(&source_prefs()));
        let (_b, good_target) = store_with(None);
        let side = |store: &FileStore| {
            Side::read(FileStore::in_dir(store.path().parent().unwrap().into()))
        };

        let (s, t) = (side(&good_source), side(&good_target));
        assert_eq!(plan(&selection, &s, &t, false), Plan::Carry);
        assert_eq!(plan(&none, &s, &t, false), Plan::Nothing);
        assert!(
            matches!(plan(&selection, &s, &t, true), Plan::Skip(why) if why.contains("running"))
        );

        let (_c, corrupt) = store_with(None);
        std::fs::create_dir_all(corrupt.path().parent().unwrap()).unwrap();
        std::fs::write(corrupt.path(), b"{ nope").unwrap();
        thegn_core::fsperm::restrict_to_owner(&corrupt.path()).unwrap();
        let bad = side(&corrupt);
        assert!(bad.error.is_some());
        assert!(matches!(plan(&selection, &bad, &t, false), Plan::Skip(_)));
        assert!(matches!(plan(&selection, &s, &bad, false), Plan::Skip(_)));
        assert_eq!(
            plan(&none, &s, &bad, false),
            Plan::Nothing,
            "a corrupt target is irrelevant when there is nothing to carry"
        );
    }

    #[test]
    fn sidebar_migrated_reads_the_marker() {
        let (_a, migrated) = store_with(Some(&source_prefs()));
        assert!(Side::read(migrated).sidebar_migrated());
        let (_b, unmarked) = store_with(Some(&ClientPrefs::default()));
        assert!(!Side::read(unmarked).sidebar_migrated());
        let (_c, missing) = store_with(None);
        assert!(!Side::read(missing).sidebar_migrated());
    }

    /// The regression: a move between two isolated profiles carries the
    /// worktree's pins and collapse marks, leaves everything else in both
    /// documents alone, removes only the moved entries from the source, and a
    /// retry after a half-finished move changes nothing.
    #[test]
    fn round_trip_between_two_isolated_profiles() {
        let (_s, source_store) = store_with(Some(&source_prefs()));
        let mut existing = ClientPrefs::default();
        existing.sidebar.set_key("pin:mine", "1");
        existing.sidebar.set_key("sidebar_cols", "60");
        let (_t, target_store) = store_with(Some(&existing));

        let leg = |source: &FileStore, target: &FileStore| {
            let source = Side::read(FileStore::in_dir(source.path().parent().unwrap().into()));
            let target = Side::read(FileStore::in_dir(target.path().parent().unwrap().into()));
            let selection = Selection::select(source.prefs.as_ref().unwrap(), &groups(&["api"]));
            let decided = plan(&selection, &source, &target, false);
            PrefsLeg::new(decided, selection, source, target)
        };

        let leg_one = leg(&source_store, &target_store);
        let mut audit = leg_one.audit();
        assert_eq!((audit.pins, audit.collapsed), (1, 1));
        leg_one.carry(&mut audit).unwrap();
        // Retry before the source is released (the cleanup failed last time).
        leg(&source_store, &target_store).carry(&mut audit).unwrap();
        leg_one.release(&mut audit);
        assert_eq!(audit.status, "carried");
        assert_eq!(audit.warning, None);

        let target = target_store.load().unwrap().unwrap();
        assert_eq!(target.sidebar.pins, ["mine", "api"]);
        assert!(target.sidebar.collapsed.contains("api"));
        assert!(!target.sidebar.collapsed.contains("api/feature"));
        assert_eq!(target.sidebar.cols, Some(60), "unrelated target state kept");
        assert!(!target.sidebar.collapsed.contains("api-v2"));

        let source = source_store.load().unwrap().unwrap();
        assert_eq!(source.sidebar.pins, ["other", "api/feature", "api-v2"]);
        assert!(!source.sidebar.collapsed.contains("api"));
        assert!(source.sidebar.collapsed.contains("api/feature"));
        assert!(source.sidebar.collapsed.contains("api-v2"));
        assert_eq!(source.sidebar.cols, Some(44), "unrelated source state kept");
        assert!(source.is_migrated(SIDEBAR_GROUP));
    }

    #[test]
    fn a_skipped_leg_writes_nothing_and_says_why() {
        let (_s, source_store) = store_with(Some(&source_prefs()));
        let (_t, target_store) = store_with(None);
        let source = Side::read(FileStore::in_dir(
            source_store.path().parent().unwrap().into(),
        ));
        let target = Side::read(FileStore::in_dir(
            target_store.path().parent().unwrap().into(),
        ));
        let selection = Selection::select(source.prefs.as_ref().unwrap(), &groups(&["api"]));
        let decided = plan(&selection, &source, &target, true);
        let leg = PrefsLeg::new(decided, selection, source, target);
        let mut audit = leg.audit();
        assert_eq!(audit.status, "skipped");
        assert!(audit.warning.as_deref().unwrap().contains("running"));
        leg.carry(&mut audit).unwrap();
        leg.release(&mut audit);
        assert_eq!(target_store.load().unwrap(), None);
        assert_eq!(source_store.load().unwrap().unwrap(), source_prefs());
    }

    #[test]
    fn the_dry_run_audit_plans_and_does_not_write() {
        let (_s, source_store) = store_with(Some(&source_prefs()));
        let (_t, target_store) = store_with(None);
        let source = Side::read(FileStore::in_dir(
            source_store.path().parent().unwrap().into(),
        ));
        let target = Side::read(FileStore::in_dir(
            target_store.path().parent().unwrap().into(),
        ));
        let selection = Selection::select(source.prefs.as_ref().unwrap(), &groups(&["api"]));
        let decided = plan(&selection, &source, &target, false);
        let audit = PrefsLeg::new(decided, selection, source, target).audit();
        assert_eq!(audit.status, "planned");
        assert_eq!(target_store.load().unwrap(), None);
    }
}
