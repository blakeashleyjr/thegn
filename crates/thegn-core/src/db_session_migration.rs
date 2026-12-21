//! SQLite implementation of the session migration store seam.
//!
//! Keep this outside `db.rs`: migration SQL is an explicit allowlist and must
//! not accidentally grow when unrelated cache tables are added.

use crate::db::Db;
use crate::issue::DispatchNote;
use crate::models::{GroupTabRow, TabGroupRow};
use crate::session_migration::{
    MigrationBundle, MigrationCleanupResult, MigrationCounts, MigrationDispatch, MigrationGroup,
    MigrationImportResult, MigrationNote, MigrationPlan, MigrationTarget, MigrationUiState,
    MigrationWorktree, imported_bundle, make_bundle, migration_tab, persisted_group, persisted_tab,
    select_groups, select_sidebar_state,
};
use crate::store::SessionMigrationStore;
use anyhow::Result;
use rusqlite::{OptionalExtension, Row, params};
use std::collections::BTreeMap;

impl SessionMigrationStore for Db {
    fn migration_snapshot(
        &self,
        source_profile: &str,
        target_profile: &str,
        active_session: &str,
        worktree_path: &str,
    ) -> Result<MigrationBundle> {
        let worktree = self
            .conn()
            .query_row(
                "SELECT worktree, COALESCE(session_name,''), COALESCE(tab_name,''),
                        COALESCE(repo_path,''), COALESCE(branch,''), COALESCE(agent,''),
                        COALESCE(created_at,0), COALESCE(location,''), COALESCE(position,0),
                        sandbox_backend, observed_backend, folder_id, env_name, sandbox_profile
                   FROM worktrees WHERE worktree=?1",
                params![worktree_path],
                map_worktree,
            )
            .optional()?
            .map(MigrationWorktree::from);

        let groups = session_groups(self, active_session)?;
        let tabs = session_tabs(self, active_session)?;
        let selected_groups = select_groups(active_session, worktree_path, &groups, &tabs);
        let group_names = selected_groups.iter().map(|g| g.name.as_str());
        let sidebar = sidebar_rows(self)?;
        let ui_state = select_sidebar_state(&sidebar, group_names);
        let dispatches = dispatches_for_worktree(self, worktree_path)?;
        let source_ids: Vec<i64> = dispatches.iter().map(|row| row.source_id).collect();
        let notes = notes_for_dispatches(self, &source_ids)?;
        let (pin_state, pin_updated_at) = session_pin(self, active_session)?;

        Ok(make_bundle(
            source_profile,
            target_profile,
            active_session,
            worktree_path,
            worktree,
            selected_groups,
            ui_state,
            dispatches,
            notes,
            pin_state,
            pin_updated_at,
        ))
    }

    fn migration_target_snapshot(
        &self,
        active_session: &str,
        worktree_path: &str,
    ) -> Result<MigrationTarget> {
        let worktree = self
            .conn()
            .query_row(
                "SELECT worktree, COALESCE(session_name,''), COALESCE(tab_name,''),
                        COALESCE(repo_path,''), COALESCE(branch,''), COALESCE(agent,''),
                        COALESCE(created_at,0), COALESCE(location,''), COALESCE(position,0),
                        sandbox_backend, observed_backend, folder_id, env_name, sandbox_profile
                   FROM worktrees WHERE worktree=?1",
                params![worktree_path],
                map_worktree,
            )
            .optional()?
            .map(MigrationWorktree::from);
        let groups = session_groups(self, active_session)?;
        let tabs = session_tabs(self, active_session)?;
        let mut tabs_by_group: BTreeMap<&str, Vec<_>> = BTreeMap::new();
        for tab in &tabs {
            tabs_by_group
                .entry(tab.group_name.as_str())
                .or_default()
                .push(migration_tab(active_session, tab.clone()));
        }
        let all_groups: Vec<MigrationGroup> = groups
            .iter()
            .map(|group| MigrationGroup {
                session_name: active_session.to_string(),
                name: group.name.clone(),
                kind: group.kind.clone(),
                worktree: group.worktree.clone(),
                ordinal: group.ordinal,
                active_tab: group.active_tab,
                tabs: tabs_by_group
                    .remove(group.name.as_str())
                    .unwrap_or_default(),
            })
            .collect();
        // Keep every sidebar row in the target snapshot. The pure planner
        // filters this to the source bundle's exact keys, and it must also see
        // orphaned/stale keys that no longer have a matching target group so a
        // conflicting value is rejected before the import transaction starts.
        let ui_state = sidebar_rows(self)?;
        let dispatches = dispatches_for_worktree(self, worktree_path)?;
        let ids: Vec<i64> = dispatches.iter().map(|row| row.source_id).collect();
        let notes = notes_for_dispatches(self, &ids)?;
        let (pin_state, pin_updated_at) = session_pin(self, active_session)?;
        let (active_tab, updated_at) = self
            .conn()
            .query_row(
                "SELECT active_tab, updated_at FROM session_state WHERE session_name=?1",
                params![active_session],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .unwrap_or((None, None));
        Ok(MigrationTarget {
            worktree,
            groups: all_groups,
            ui_state,
            dispatches,
            notes,
            pin_state,
            pin_updated_at,
            active_tab,
            updated_at,
        })
    }

    fn import_migration(&self, plan: &MigrationPlan) -> Result<MigrationImportResult> {
        let bundle = &plan.bundle;
        let mut result = MigrationImportResult {
            counts: MigrationCounts::default(),
            dispatch_id_map: BTreeMap::new(),
            fingerprint: plan.fingerprint.clone(),
        };
        // IMMEDIATE: the write lock must be held before the re-plan reads.
        // A deferred transaction reads a snapshot first and then fails with
        // SQLITE_BUSY_SNAPSHOT (no busy wait) if the live target daemon
        // commits any write before the first INSERT.
        self.transaction_immediate(|db| {
            // Re-run conflict/resume planning under the target write
            // transaction. The target may have changed after the read-only
            // preflight; never let INSERT OR IGNORE silently turn that race
            // into a partial import.
            let current_target =
                db.migration_target_snapshot(&bundle.session_name, &bundle.worktree_path)?;
            let current_plan = crate::session_migration::plan_migration(
                bundle.clone(),
                current_target,
                plan.history,
            )?;
            // The fingerprint deliberately excludes target-owned worktree
            // metadata. An otherwise resumed import may therefore still need
            // to restore a missing registration before source cleanup.
            let worktree_ready =
                bundle.worktree.is_none() || current_plan.target.worktree.is_some();
            if current_plan.resumed {
                if !worktree_ready && let Some(worktree) = &bundle.worktree {
                    result.counts.worktrees = insert_worktree(db, worktree)?;
                }
                for (source, target) in bundle
                    .dispatches
                    .iter()
                    .zip(current_plan.target.dispatches.iter())
                {
                    result
                        .dispatch_id_map
                        .insert(source.source_id, target.source_id);
                }
                return Ok(());
            }
            if worktree_ready && db.confirm_migration(&current_plan)? {
                return Ok(());
            }
            let imported = imported_bundle(bundle, plan.history);
            if let Some(worktree) = &bundle.worktree {
                result.counts.worktrees = insert_worktree(db, worktree)?;
            }
            let conn = db.conn();
            let mut insert_group = conn.prepare(
                "INSERT OR IGNORE INTO tab_groups
                   (session_name,name,kind,worktree,ordinal,active_tab)
                 VALUES (?1,?2,?3,?4,?5,?6)",
            )?;
            let mut insert_tab = conn.prepare(
                "INSERT OR IGNORE INTO group_tabs
                   (session_name,group_name,ordinal,title,pane_tree,focused_pane,
                    pane_cwds,pane_cmds,pane_sessions,scrollback_snapshot)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,NULLIF(?9,''),?10)",
            )?;
            for group in &imported.groups {
                let row = persisted_group(group);
                result.counts.tab_groups += insert_group.execute(params![
                    group.session_name,
                    row.name,
                    row.kind,
                    row.worktree,
                    row.ordinal,
                    row.active_tab,
                ])?;
                for tab in &group.tabs {
                    let row = persisted_tab(tab);
                    result.counts.group_tabs += insert_tab.execute(params![
                        tab.session_name,
                        row.group_name,
                        row.ordinal,
                        row.title,
                        row.pane_tree,
                        row.focused_pane,
                        row.pane_cwds,
                        row.pane_cmds,
                        "",
                        row.scrollback_snapshot,
                    ])?;
                }
            }
            let mut insert_ui = conn.prepare(
                "INSERT OR IGNORE INTO ui_state(scope,key,value) VALUES (?1,?2,?3)",
            )?;
            for row in &bundle.ui_state {
                result.counts.ui_state +=
                    insert_ui.execute(params![row.scope, row.key, row.value])?;
            }
            if let Some(pin) = &bundle.pin_state {
                db.conn().execute(
                    "INSERT INTO session_state(session_name,pin_state,updated_at)
                       VALUES (?1,?2,?3)
                     ON CONFLICT(session_name) DO UPDATE SET pin_state=excluded.pin_state",
                    params![bundle.session_name, pin, bundle.pin_updated_at],
                )?;
            }
            let mut insert_dispatch = conn.prepare(
                "INSERT INTO agent_dispatches
                   (issue_id,worktree_path,agent_name,dispatched_at_ms,status,stage,
                    parent_id,session_id,artifact_path,note,chunk_path,report,chunk_scope,
                    dispatch_kind)
                 VALUES (?1,?2,?3,?4,?5,?6,NULL,NULL,?7,?8,?9,?10,?11,?12)",
            )?;
            for (dispatch, row) in bundle.dispatches.iter().zip(&imported.dispatches) {
                insert_dispatch.execute(params![
                    dispatch.issue_id,
                    dispatch.worktree_path,
                    dispatch.agent_name,
                    dispatch.dispatched_at_ms,
                    row.status,
                    row.stage,
                    row.artifact_path,
                    row.note,
                    row.chunk_path,
                    row.report,
                    row.chunk_scope,
                    crate::pipeline_run::classify_dispatch_kind(
                        row.stage.as_deref(),
                        row.artifact_path.as_deref(),
                    ),
                ])?;
                result
                    .dispatch_id_map
                    .insert(dispatch.source_id, conn.last_insert_rowid());
                result.counts.dispatches += 1;
            }
            let mut update_parent = conn.prepare(
                "UPDATE agent_dispatches SET parent_id=?1,session_id=NULL WHERE id=?2",
            )?;
            for dispatch in &bundle.dispatches {
                let Some(target_id) = result.dispatch_id_map.get(&dispatch.source_id) else {
                    continue;
                };
                let parent = dispatch
                    .parent_id
                    .and_then(|id| result.dispatch_id_map.get(&id).copied());
                update_parent.execute(params![parent, target_id])?;
            }
            let mut insert_note = conn.prepare(
                "INSERT INTO agent_dispatch_notes(dispatch_id,created_at_ms,text)
                 VALUES (?1,?2,?3)",
            )?;
            for note in &imported.notes {
                let Some(dispatch_id) = result.dispatch_id_map.get(&note.dispatch_id) else {
                    continue;
                };
                insert_note.execute(params![dispatch_id, note.created_at_ms, note.text])?;
                result.counts.dispatch_notes += 1;
            }
            Ok(())
        })?;
        Ok(result)
    }

    fn confirm_migration(&self, plan: &MigrationPlan) -> Result<bool> {
        let target =
            self.migration_target_snapshot(&plan.bundle.session_name, &plan.bundle.worktree_path)?;
        let actual = crate::session_migration::target_subset(&plan.bundle, &target);
        if actual.fingerprint() != plan.fingerprint {
            return Ok(false);
        }
        // The fingerprint excludes registration metadata (a target-owned or
        // missing registration must not break the read-back), so compare the
        // user-owned pin exactly -- but only when the source has a
        // registration: `plan_migration` only conflicts when both sides are
        // registered, so an unregistered source leaves the target's row (and
        // its pin) target-owned.
        Ok(match plan.bundle.worktree.as_ref() {
            None => true,
            Some(source) => target
                .worktree
                .as_ref()
                .is_some_and(|registered| registered.sandbox_profile == source.sandbox_profile),
        })
    }

    fn cleanup_migration(&self, bundle: &MigrationBundle) -> Result<MigrationCleanupResult> {
        let mut result = MigrationCleanupResult::default();
        // IMMEDIATE for the same reason as `import_migration`: the equality
        // check and the deletes must share one write-locked snapshot.
        self.transaction_immediate(|db| {
            let mut current = db.migration_snapshot(
                &bundle.source_profile,
                &bundle.target_profile,
                &bundle.session_name,
                &bundle.worktree_path,
            )?;
            if bundle.ui_state_in_prefs {
                // The bundle excluded the (dead) database sidebar rows; compare
                // like with like. Only rows the bundle lists are ever deleted.
                current.ui_state.clear();
                current.ui_state_in_prefs = true;
            }
            if current != *bundle {
                anyhow::bail!("source migration state changed after preflight; refusing cleanup");
            }
            let conn = db.conn();
            let group_names: Vec<&str> = bundle
                .groups
                .iter()
                .map(|group| group.name.as_str())
                .collect();
            {
                let mut delete_tabs = conn.prepare(
                    "DELETE FROM group_tabs WHERE session_name=?1 AND group_name=?2",
                )?;
                let mut delete_groups = conn.prepare(
                    "DELETE FROM tab_groups WHERE session_name=?1 AND name=?2 AND worktree=?3",
                )?;
                for name in group_names {
                    result.counts.group_tabs +=
                        delete_tabs.execute(params![bundle.session_name, name])?;
                    result.counts.tab_groups += delete_groups.execute(params![
                        bundle.session_name,
                        name,
                        bundle.worktree_path
                    ])?;
                }
            }
            {
                let mut delete_ui =
                    conn.prepare("DELETE FROM ui_state WHERE scope=?1 AND key=?2")?;
                for row in &bundle.ui_state {
                    result.counts.ui_state +=
                        delete_ui.execute(params![row.scope, row.key])?;
                }
            }
            {
                let mut delete_note = conn.prepare(
                    "DELETE FROM agent_dispatch_notes WHERE id=?1 AND dispatch_id=?2",
                )?;
                for note in &bundle.notes {
                    result.counts.dispatch_notes +=
                        delete_note.execute(params![note.source_id, note.dispatch_id])?;
                }
            }
            {
                let mut delete_dispatch = conn.prepare(
                    "DELETE FROM agent_dispatches WHERE id=?1 AND worktree_path=?2",
                )?;
                for dispatch in &bundle.dispatches {
                    result.counts.dispatches += delete_dispatch.execute(params![
                        dispatch.source_id,
                        bundle.worktree_path
                    ])?;
                }
            }
            result.counts.attention = db.conn().execute(
                "DELETE FROM session_attention WHERE worktree_path=?1",
                params![bundle.worktree_path],
            )?;
            if bundle.pin_state.is_some() {
                db.conn().execute(
                    "UPDATE session_state SET pin_state=NULL WHERE session_name=?1",
                    params![bundle.session_name],
                )?;
            }
            result.counts.worktrees = db.conn().execute(
                "DELETE FROM worktrees WHERE worktree=?1",
                params![bundle.worktree_path],
            )?;
            Ok(())
        })?;
        result.source_deleted = true;
        Ok(result)
    }
}

fn map_worktree(row: &Row<'_>) -> rusqlite::Result<crate::models::WorktreeRow> {
    Ok(crate::models::WorktreeRow {
        worktree: row.get(0)?,
        session_name: row.get(1)?,
        tab_name: row.get(2)?,
        repo_root: row.get(3)?,
        branch: row.get(4)?,
        agent: row.get(5)?,
        created_at: row.get(6)?,
        location: row.get(7)?,
        position: row.get(8)?,
        sandbox_backend: row.get(9)?,
        observed_backend: row.get(10)?,
        folder_id: row.get(11)?,
        env_name: row.get(12)?,
        sandbox_profile: row.get(13)?,
    })
}

fn session_groups(db: &Db, session: &str) -> Result<Vec<TabGroupRow>> {
    let mut stmt = db.conn().prepare(
        "SELECT name,kind,worktree,ordinal,active_tab FROM tab_groups
           WHERE session_name=?1 ORDER BY ordinal,name",
    )?;
    Ok(stmt
        .query_map(params![session], |row| {
            Ok(TabGroupRow {
                name: row.get(0)?,
                kind: row.get(1)?,
                worktree: row.get(2)?,
                ordinal: row.get(3)?,
                active_tab: row.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

fn session_tabs(db: &Db, session: &str) -> Result<Vec<GroupTabRow>> {
    let mut stmt = db.conn().prepare(
        "SELECT group_name,ordinal,title,pane_tree,focused_pane,COALESCE(pane_cwds,''),
                COALESCE(pane_cmds,''),COALESCE(pane_sessions,''),COALESCE(scrollback_snapshot,'')
           FROM group_tabs WHERE session_name=?1 ORDER BY group_name,ordinal",
    )?;
    Ok(stmt
        .query_map(params![session], |row| {
            Ok(GroupTabRow {
                group_name: row.get(0)?,
                ordinal: row.get(1)?,
                title: row.get(2)?,
                pane_tree: row.get(3)?,
                focused_pane: row.get(4)?,
                pane_cwds: row.get(5)?,
                pane_cmds: row.get(6)?,
                pane_sessions: row.get(7)?,
                scrollback_snapshot: row.get(8)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

fn sidebar_rows(db: &Db) -> Result<Vec<MigrationUiState>> {
    let mut stmt = db
        .conn()
        .prepare("SELECT scope,key,value FROM ui_state WHERE scope='sidebar' ORDER BY key")?;
    Ok(stmt
        .query_map([], |row| {
            Ok(MigrationUiState {
                scope: row.get(0)?,
                key: row.get(1)?,
                value: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

fn dispatches_for_worktree(db: &Db, worktree: &str) -> Result<Vec<MigrationDispatch>> {
    let mut stmt = db.conn().prepare(
        "SELECT id,issue_id,worktree_path,agent_name,dispatched_at_ms,status,stage,parent_id,
                session_id,artifact_path,note,chunk_path,report,chunk_scope
           FROM agent_dispatches WHERE worktree_path=?1 ORDER BY id",
    )?;
    Ok(stmt
        .query_map(params![worktree], |row| {
            Ok(MigrationDispatch {
                source_id: row.get(0)?,
                issue_id: row.get(1)?,
                worktree_path: row.get(2)?,
                agent_name: row.get(3)?,
                dispatched_at_ms: row.get(4)?,
                status: row.get(5)?,
                stage: row.get(6)?,
                parent_id: row.get(7)?,
                session_id: row.get(8)?,
                artifact_path: row.get(9)?,
                note: row.get(10)?,
                chunk_path: row.get(11)?,
                report: row.get(12)?,
                chunk_scope: row.get(13)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

fn insert_worktree(db: &Db, worktree: &MigrationWorktree) -> Result<usize> {
    Ok(db.conn().execute(
        "INSERT OR IGNORE INTO worktrees
           (worktree, session_name, tab_name, repo_path, branch, agent,
            created_at, location, position, sandbox_backend, observed_backend,
            folder_id, env_name, sandbox_profile)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
        params![
            worktree.worktree,
            worktree.session_name,
            worktree.tab_name,
            worktree.repo_root,
            worktree.branch,
            worktree.agent,
            worktree.created_at,
            worktree.location,
            worktree.position,
            worktree.sandbox_backend,
            worktree.observed_backend,
            worktree.folder_id,
            worktree.env_name,
            worktree.sandbox_profile,
        ],
    )?)
}

fn notes_for_dispatches(db: &Db, dispatch_ids: &[i64]) -> Result<Vec<MigrationNote>> {
    let mut out = Vec::new();
    let mut stmt = db.conn().prepare(
        "SELECT id,dispatch_id,created_at_ms,text FROM agent_dispatch_notes
           WHERE dispatch_id=?1 ORDER BY created_at_ms,id",
    )?;
    for dispatch_id in dispatch_ids {
        let rows = stmt.query_map(params![dispatch_id], |row| {
            Ok(MigrationNote::from(DispatchNote {
                id: row.get(0)?,
                dispatch_id: row.get(1)?,
                created_at_ms: row.get(2)?,
                text: row.get(3)?,
            }))
        })?;
        out.extend(rows.collect::<rusqlite::Result<Vec<_>>>()?);
    }
    Ok(out)
}

fn session_pin(db: &Db, session: &str) -> Result<(Option<String>, Option<i64>)> {
    Ok(db
        .conn()
        .query_row(
            "SELECT pin_state,updated_at FROM session_state WHERE session_name=?1",
            params![session],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .unwrap_or((None, None)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_migration::{HistoryPolicy, MigrationConflict, plan_migration};
    use crate::store::SessionMigrationStore;

    fn history_fixture() -> (Db, Db, MigrationBundle) {
        let source = Db::open_memory().unwrap();
        let target = Db::open_memory().unwrap();
        source.conn().execute(
            "INSERT INTO worktrees(worktree,session_name,tab_name,repo_path,branch,agent,created_at,location,position)
             VALUES('/history','source','tab','/repo','feature','agent',1,'',3)",
            [],
        ).unwrap();
        source
            .conn()
            .execute(
                "INSERT INTO tab_groups(session_name,name,kind,worktree,ordinal,active_tab)
             VALUES('source','history','branch','/history',0,0)",
                [],
            )
            .unwrap();
        source.conn().execute(
            "INSERT INTO group_tabs(session_name,group_name,ordinal,title,pane_tree,pane_cwds,pane_cmds,scrollback_snapshot)
             VALUES('source','history',0,'tab','{}','{}','SECRET_COMMAND','SECRET_SCROLLBACK')",
            [],
        ).unwrap();
        source.conn().execute(
            "INSERT INTO agent_dispatches(issue_id,worktree_path,agent_name,dispatched_at_ms,status,note,report)
             VALUES('THE-1167','/history','agent',1,'running','SECRET_NOTE','SECRET_REPORT')",
            [],
        ).unwrap();
        let source_id = source.conn().last_insert_rowid();
        source
            .conn()
            .execute(
                "INSERT INTO agent_dispatch_notes(dispatch_id,created_at_ms,text)
             VALUES(?1,2,'SECRET_NOTE_ROW')",
                params![source_id],
            )
            .unwrap();
        let bundle = source
            .migration_snapshot("default", "target", "source", "/history")
            .unwrap();
        (source, target, bundle)
    }

    #[test]
    fn db_import_clears_ephemeral_ids_remaps_dispatches_and_cleans_exact_rows() {
        let source = Db::open_memory().unwrap();
        let target = Db::open_memory().unwrap();
        source
            .conn()
            .execute(
                "INSERT INTO worktrees(worktree,session_name,tab_name,repo_path,branch,agent,created_at,location,position)
                 VALUES('/w','source','tab','/repo','feature','agent',1,'',3)",
                [],
            )
            .unwrap();
        source
            .conn()
            .execute(
                "INSERT INTO tab_groups(session_name,name,kind,worktree,ordinal,active_tab)
                 VALUES('source','g','branch','/w',0,1)",
                [],
            )
            .unwrap();
        source
            .conn()
            .execute(
                "INSERT INTO group_tabs(session_name,group_name,ordinal,title,pane_tree,pane_sessions)
                 VALUES('source','g',0,'t','{}','source-daemon')",
                [],
            )
            .unwrap();
        source
            .conn()
            .execute(
                "INSERT INTO ui_state(scope,key,value) VALUES('sidebar','pin:g','1')",
                [],
            )
            .unwrap();
        source
            .conn()
            .execute(
                "INSERT INTO session_state(session_name,active_tab,pin_state,updated_at)
                 VALUES('source','keep','[\"g\"]',7)",
                [],
            )
            .unwrap();
        source
            .conn()
            .execute(
                "INSERT INTO agent_dispatches(issue_id,worktree_path,agent_name,dispatched_at_ms,status,session_id)
                 VALUES('a','/w','one',1,'queued','source-daemon')",
                [],
            )
            .unwrap();
        let parent = source.conn().last_insert_rowid();
        source
            .conn()
            .execute(
                "INSERT INTO agent_dispatches(issue_id,worktree_path,agent_name,dispatched_at_ms,status,parent_id,session_id)
                 VALUES('b','/w','two',2,'running',?1,'source-daemon-2')",
                params![parent],
            )
            .unwrap();
        source
            .conn()
            .execute(
                "INSERT INTO agent_dispatch_notes(dispatch_id,created_at_ms,text)
                 VALUES(?1,3,'progress')",
                params![parent],
            )
            .unwrap();
        target
            .conn()
            .execute(
                "INSERT INTO session_state(session_name,active_tab,updated_at)
                 VALUES('source','keep',99)",
                [],
            )
            .unwrap();
        target
            .conn()
            .execute(
                "INSERT INTO worktrees(worktree,session_name,tab_name,repo_path,branch,agent,created_at,location,position)
                 VALUES('/w','target','target-tab','/target-repo','target-branch','target-agent',88,'target-location',8)",
                [],
            )
            .unwrap();
        let bundle = source
            .migration_snapshot("default", "target", "source", "/w")
            .unwrap();
        let target_state = target.migration_target_snapshot("source", "/w").unwrap();
        let plan = plan_migration(bundle.clone(), target_state, HistoryPolicy::Include).unwrap();
        let imported = target.import_migration(&plan).unwrap();
        assert_eq!(imported.counts.dispatches, 2);
        assert_eq!(imported.counts.dispatch_notes, 1);
        assert!(target.confirm_migration(&plan).unwrap());
        let rows = dispatches_for_worktree(&target, "/w").unwrap();
        assert!(rows.iter().all(|row| row.session_id.is_none()));
        assert!(rows.iter().all(|row| row.status == "abandoned"));
        assert_eq!(rows[1].parent_id, Some(rows[0].source_id));
        let note_dispatch: i64 = target
            .conn()
            .query_row("SELECT dispatch_id FROM agent_dispatch_notes", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(note_dispatch, rows[0].source_id);
        let tabs = session_tabs(&target, "source").unwrap();
        assert!(tabs[0].pane_sessions.is_empty());
        let state = target
            .conn()
            .query_row(
                "SELECT active_tab,pin_state FROM session_state WHERE session_name='source'",
                [],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(state, (Some("keep".into()), Some("[\"g\"]".into())));
        let target_branch: String = target
            .conn()
            .query_row(
                "SELECT branch FROM worktrees WHERE worktree='/w'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(target_branch, "target-branch");
        source.cleanup_migration(&bundle).unwrap();
        assert!(
            source
                .migration_snapshot("default", "target", "source", "/w")
                .unwrap()
                .worktree
                .is_none()
        );
        assert_eq!(
            target.import_migration(&plan).unwrap().counts,
            MigrationCounts::default()
        );
    }

    #[test]
    fn db_import_drops_content_history_by_default() {
        let (source, target, bundle) = history_fixture();
        let plan = plan_migration(
            bundle.clone(),
            target
                .migration_target_snapshot("source", "/history")
                .unwrap(),
            HistoryPolicy::Drop,
        )
        .unwrap();
        target.import_migration(&plan).unwrap();

        let tabs = session_tabs(&target, "source").unwrap();
        assert_eq!(tabs[0].scrollback_snapshot, "");
        assert_eq!(tabs[0].pane_cmds, "");
        let dispatches = dispatches_for_worktree(&target, "/history").unwrap();
        assert_eq!(dispatches[0].report, None);
        assert_eq!(
            dispatches[0].note.as_deref(),
            Some("[migrated while running: not resumed]")
        );
        let note_rows: i64 = target
            .conn()
            .query_row("SELECT COUNT(*) FROM agent_dispatch_notes", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(note_rows, 0);
        assert!(target.confirm_migration(&plan).unwrap());
        assert_eq!(
            target.import_migration(&plan).unwrap().counts,
            MigrationCounts::default()
        );
        assert!(source.cleanup_migration(&bundle).unwrap().source_deleted);
    }

    #[test]
    fn db_import_scopes_pane_cwds_to_the_moved_worktree() {
        let (_source, target, mut bundle) = history_fixture();
        bundle.groups[0].tabs[0].pane_cwds = r#"{"1":"/history/sub","2":"/elsewhere"}"#.into();
        let plan = plan_migration(
            bundle,
            target
                .migration_target_snapshot("source", "/history")
                .unwrap(),
            HistoryPolicy::Drop,
        )
        .unwrap();

        target.import_migration(&plan).unwrap();

        let tabs = session_tabs(&target, "source").unwrap();
        let cwds: BTreeMap<u32, String> = serde_json::from_str(&tabs[0].pane_cwds).unwrap();
        assert_eq!(cwds, BTreeMap::from([(1, "/history/sub".into())]));
        assert!(target.confirm_migration(&plan).unwrap());
        assert_eq!(
            target.import_migration(&plan).unwrap().counts,
            MigrationCounts::default()
        );
    }

    #[test]
    fn db_import_include_history_carries_content_unchanged() {
        let (_source, target, bundle) = history_fixture();
        let plan = plan_migration(
            bundle,
            target
                .migration_target_snapshot("source", "/history")
                .unwrap(),
            HistoryPolicy::Include,
        )
        .unwrap();
        target.import_migration(&plan).unwrap();

        let tabs = session_tabs(&target, "source").unwrap();
        assert_eq!(tabs[0].scrollback_snapshot, "SECRET_SCROLLBACK");
        assert_eq!(tabs[0].pane_cmds, "SECRET_COMMAND");
        let dispatches = dispatches_for_worktree(&target, "/history").unwrap();
        assert_eq!(dispatches[0].report.as_deref(), Some("SECRET_REPORT"));
        assert!(
            dispatches[0]
                .note
                .as_deref()
                .unwrap()
                .ends_with("SECRET_NOTE")
        );
        let note: String = target
            .conn()
            .query_row("SELECT text FROM agent_dispatch_notes", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(note, "SECRET_NOTE_ROW");
    }

    #[test]
    fn db_import_does_not_skip_a_worktree_only_bundle() {
        let source = Db::open_memory().unwrap();
        let target = Db::open_memory().unwrap();
        source
            .conn()
            .execute(
                "INSERT INTO worktrees(worktree,session_name,tab_name,repo_path,branch,agent,created_at,location,position)
                 VALUES('/only','source','tab','/repo','feature','agent',1,'',3)",
                [],
            )
            .unwrap();

        let bundle = source
            .migration_snapshot("default", "target", "source", "/only")
            .unwrap();
        let plan = plan_migration(
            bundle,
            target.migration_target_snapshot("source", "/only").unwrap(),
            HistoryPolicy::Include,
        )
        .unwrap();
        let imported = target.import_migration(&plan).unwrap();

        assert_eq!(imported.counts.worktrees, 1);
        assert!(
            target
                .migration_target_snapshot("source", "/only")
                .unwrap()
                .worktree
                .is_some()
        );
    }

    #[test]
    fn session_move_carries_the_worktree_sandbox_profile_pin() {
        let source = Db::open_memory().unwrap();
        let target = Db::open_memory().unwrap();
        source
            .conn()
            .execute(
                "INSERT INTO worktrees(worktree,session_name,tab_name,repo_path,branch,agent,created_at,location,position,sandbox_profile)
                 VALUES('/sealed','source','tab','/repo','feature','agent',1,'',3,'sealed')",
                [],
            )
            .unwrap();

        let bundle = source
            .migration_snapshot("default", "target", "source", "/sealed")
            .unwrap();
        let plan = plan_migration(
            bundle,
            target
                .migration_target_snapshot("source", "/sealed")
                .unwrap(),
            HistoryPolicy::Include,
        )
        .unwrap();
        target.import_migration(&plan).unwrap();

        let moved = target
            .migration_target_snapshot("source", "/sealed")
            .unwrap()
            .worktree
            .unwrap();
        assert_eq!(moved.sandbox_profile.as_deref(), Some("sealed"));
    }

    #[test]
    fn plan_refuses_a_target_registration_with_a_different_worktree_pin() {
        let source = Db::open_memory().unwrap();
        let target = Db::open_memory().unwrap();
        source
            .conn()
            .execute(
                "INSERT INTO worktrees(worktree,session_name,tab_name,repo_path,branch,agent,created_at,location,position,sandbox_profile)\n                 VALUES('/sealed','default','tab','/repo','feature','agent',1,'',3,'sealed')",
                [],
            )
            .unwrap();
        // The target already registers the same worktree under a different
        // (here: unpinned) profile — the silent `INSERT OR IGNORE` case.
        target
            .conn()
            .execute(
                "INSERT INTO worktrees(worktree,session_name,tab_name,repo_path,branch,agent,created_at,location,position)\n                 VALUES('/sealed','default','tab','/repo','feature','agent',1,'',3)",
                [],
            )
            .unwrap();

        let bundle = source
            .migration_snapshot("default", "target", "default", "/sealed")
            .unwrap();
        let conflict = plan_migration(
            bundle,
            target
                .migration_target_snapshot("default", "/sealed")
                .unwrap(),
            HistoryPolicy::Include,
        )
        .unwrap_err();
        assert_eq!(conflict, MigrationConflict::SandboxProfile);
        // Planning refused before any write: the target keeps exactly its own
        // registration and gains no imported presentation rows.
        let target_state = target
            .migration_target_snapshot("default", "/sealed")
            .unwrap();
        assert!(target_state.worktree.is_some());
        assert_eq!(target_state.worktree.unwrap().sandbox_profile, None);
        assert!(target_state.groups.is_empty());
    }

    #[test]
    fn unregistered_source_move_confirms_against_a_pinned_target_registration() {
        let source = Db::open_memory().unwrap();
        let target = Db::open_memory().unwrap();
        source
            .conn()
            .execute(
                "INSERT INTO tab_groups(session_name,name,kind,worktree,ordinal,active_tab)
                 VALUES('default','x','worktree','/x',0,0)",
                [],
            )
            .unwrap();
        target
            .conn()
            .execute(
                "INSERT INTO worktrees(worktree,session_name,tab_name,repo_path,branch,agent,created_at,location,position,sandbox_profile)
                 VALUES('/x','default','tab','/repo','feature','agent',1,'',3,'sealed')",
                [],
            )
            .unwrap();

        let bundle = source
            .migration_snapshot("default", "target", "default", "/x")
            .unwrap();
        assert!(bundle.worktree.is_none());
        let plan = plan_migration(
            bundle,
            target.migration_target_snapshot("default", "/x").unwrap(),
            HistoryPolicy::Include,
        )
        .unwrap();
        target.import_migration(&plan).unwrap();
        assert!(target.confirm_migration(&plan).unwrap());
        let moved = target
            .migration_target_snapshot("default", "/x")
            .unwrap()
            .worktree
            .unwrap();
        assert_eq!(moved.sandbox_profile.as_deref(), Some("sealed"));
    }

    #[test]
    fn import_aborts_when_a_conflicting_pin_registration_appears_after_planning() {
        let source = Db::open_memory().unwrap();
        let target = Db::open_memory().unwrap();
        source
            .conn()
            .execute_batch(
                "INSERT INTO worktrees
                   (worktree,session_name,tab_name,repo_path,branch,agent,created_at,location,position,sandbox_profile)
                 VALUES('/race','default','tab','/repo','feature','agent',1,'',3,'sealed');
                 INSERT INTO tab_groups(session_name,name,kind,worktree,ordinal,active_tab)
                 VALUES('default','race','worktree','/race',0,0);",
            )
            .unwrap();
        let bundle = source
            .migration_snapshot("default", "target", "default", "/race")
            .unwrap();
        // Plan against an empty target: no conflict yet.
        let plan = plan_migration(
            bundle,
            target
                .migration_target_snapshot("default", "/race")
                .unwrap(),
            HistoryPolicy::Include,
        )
        .unwrap();
        // A registration with a different pin lands before the import runs.
        target
            .conn()
            .execute(
                "INSERT INTO worktrees(worktree,session_name,tab_name,repo_path,branch,agent,created_at,location,position)
                 VALUES('/race','default','tab','/repo','feature','agent',1,'',3)",
                [],
            )
            .unwrap();

        assert!(target.import_migration(&plan).is_err());
        let state = target
            .migration_target_snapshot("default", "/race")
            .unwrap();
        assert!(state.groups.is_empty(), "a refused import writes nothing");
        assert_eq!(state.worktree.unwrap().sandbox_profile, None);
    }

    #[test]
    fn resumed_import_restores_a_missing_worktree_registration_with_its_pin() {
        let source = Db::open_memory().unwrap();
        let target = Db::open_memory().unwrap();
        source
            .conn()
            .execute_batch(
                "INSERT INTO worktrees\n                   (worktree,session_name,tab_name,repo_path,branch,agent,created_at,location,position,sandbox_profile)\n                 VALUES('/resume','default','tab','/repo','feature','agent',1,'',3,'sealed');\n                 INSERT INTO tab_groups(session_name,name,kind,worktree,ordinal,active_tab)\n                 VALUES('default','resume','worktree','/resume',0,0);",
            )
            .unwrap();
        // A prior import committed the presentation rows but not the
        // registration (e.g. it was interrupted before the worktree insert).
        target
            .conn()
            .execute(
                "INSERT INTO tab_groups(session_name,name,kind,worktree,ordinal,active_tab)\n                 VALUES('default','resume','worktree','/resume',0,0)",
                [],
            )
            .unwrap();

        let bundle = source
            .migration_snapshot("default", "target", "default", "/resume")
            .unwrap();
        let plan = plan_migration(
            bundle,
            target
                .migration_target_snapshot("default", "/resume")
                .unwrap(),
            HistoryPolicy::Include,
        )
        .unwrap();
        assert!(
            plan.resumed,
            "a missing target registration must not break the resume"
        );

        let imported = target.import_migration(&plan).unwrap();
        assert_eq!(imported.counts.worktrees, 1);
        let target_state = target
            .migration_target_snapshot("default", "/resume")
            .unwrap();
        let moved = target_state.worktree.expect("registration restored");
        assert_eq!(moved.sandbox_profile.as_deref(), Some("sealed"));
        assert_eq!(
            target_state.groups.len(),
            1,
            "resume must not duplicate groups"
        );
        assert!(target.confirm_migration(&plan).unwrap());
    }

    #[test]
    fn resumed_import_restores_a_missing_worktree_registration() {
        let source = Db::open_memory().unwrap();
        let target = Db::open_memory().unwrap();
        source
            .conn()
            .execute_batch(
                "INSERT INTO worktrees
                   (worktree,session_name,tab_name,repo_path,branch,agent,created_at,location,position)
                 VALUES('/resume','default','tab','/repo','feature','agent',1,'',3);
                 INSERT INTO tab_groups(session_name,name,kind,worktree,ordinal,active_tab)
                 VALUES('default','resume','worktree','/resume',0,0);",
            )
            .unwrap();
        target
            .conn()
            .execute(
                "INSERT INTO tab_groups(session_name,name,kind,worktree,ordinal,active_tab)
                 VALUES('default','resume','worktree','/resume',0,0)",
                [],
            )
            .unwrap();

        let bundle = source
            .migration_snapshot("default", "target", "default", "/resume")
            .unwrap();
        let plan = plan_migration(
            bundle,
            target
                .migration_target_snapshot("default", "/resume")
                .unwrap(),
            HistoryPolicy::Include,
        )
        .unwrap();
        assert!(plan.resumed, "matching presentation rows form a resume");

        let imported = target.import_migration(&plan).unwrap();
        assert_eq!(imported.counts.worktrees, 1);
        let target_state = target
            .migration_target_snapshot("default", "/resume")
            .unwrap();
        assert!(target_state.worktree.is_some());
        assert_eq!(
            target_state.groups.len(),
            1,
            "resume must not duplicate groups"
        );
        assert!(target.confirm_migration(&plan).unwrap());
    }

    #[test]
    fn migration_preserves_unrecognized_dispatch_status_verbatim() {
        let source = Db::open_memory().unwrap();
        let target = Db::open_memory().unwrap();
        source
            .conn()
            .execute(
                "INSERT INTO agent_dispatches
                   (issue_id,worktree_path,agent_name,dispatched_at_ms,status)
                 VALUES('THE-55','/future','agent',1,'future_state')",
                [],
            )
            .unwrap();

        let bundle = source
            .migration_snapshot("default", "target", "default", "/future")
            .unwrap();
        assert_eq!(bundle.dispatches[0].status, "future_state");
        let plan = plan_migration(
            bundle,
            target
                .migration_target_snapshot("default", "/future")
                .unwrap(),
            HistoryPolicy::Include,
        )
        .unwrap();
        target.import_migration(&plan).unwrap();

        let status: String = target
            .conn()
            .query_row(
                "SELECT status FROM agent_dispatches WHERE worktree_path='/future'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(status, "future_state");
        assert!(target.confirm_migration(&plan).unwrap());
    }

    #[test]
    fn migration_preserves_admitted_chunk_scope_verbatim() {
        let source = Db::open_memory().unwrap();
        let target = Db::open_memory().unwrap();
        source
            .conn()
            .execute(
                "INSERT INTO agent_dispatches
                   (issue_id,worktree_path,agent_name,dispatched_at_ms,status)
                 VALUES('THE-214','/scope','agent',1,'running')",
                [],
            )
            .unwrap();
        source
            .conn()
            .execute(
                "UPDATE agent_dispatches SET chunk_scope=?1 WHERE worktree_path='/scope'",
                [r#"{"v":1,"files":["src/**"]}"#],
            )
            .unwrap();

        let bundle = source
            .migration_snapshot("default", "target", "default", "/scope")
            .unwrap();
        let plan = plan_migration(
            bundle,
            target
                .migration_target_snapshot("default", "/scope")
                .unwrap(),
            HistoryPolicy::Include,
        )
        .unwrap();
        target.import_migration(&plan).unwrap();

        let migrated_id: i64 = target
            .conn()
            .query_row(
                "SELECT id FROM agent_dispatches WHERE worktree_path='/scope'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            target.dispatch_chunk_scope(migrated_id).unwrap(),
            Some(vec!["src/**".to_string()])
        );
        assert!(target.confirm_migration(&plan).unwrap());
    }

    #[test]
    fn orphan_target_sidebar_key_conflicts_during_preflight() {
        let source = Db::open_memory().unwrap();
        let target = Db::open_memory().unwrap();
        source
            .conn()
            .execute(
                "INSERT INTO tab_groups(session_name,name,kind,worktree,ordinal,active_tab)
                 VALUES('default','stale','worktree','/w',0,0)",
                [],
            )
            .unwrap();
        source
            .conn()
            .execute(
                "INSERT INTO ui_state(scope,key,value) VALUES('sidebar','pin:stale','source')",
                [],
            )
            .unwrap();
        target
            .conn()
            .execute(
                "INSERT INTO ui_state(scope,key,value) VALUES('sidebar','pin:stale','target')",
                [],
            )
            .unwrap();

        let bundle = source
            .migration_snapshot("default", "target", "default", "/w")
            .unwrap();
        let target_state = target.migration_target_snapshot("default", "/w").unwrap();

        assert_eq!(
            plan_migration(bundle, target_state, HistoryPolicy::Include),
            Err(MigrationConflict::UiState("pin:stale".into()))
        );
    }

    #[test]
    fn identical_target_sidebar_key_and_pin_do_not_block_a_first_move() {
        let source = Db::open_memory().unwrap();
        let target = Db::open_memory().unwrap();
        source
            .conn()
            .execute(
                "INSERT INTO tab_groups(session_name,name,kind,worktree,ordinal,active_tab)
                 VALUES('default','app','worktree','/w',0,0)",
                [],
            )
            .unwrap();
        for db in [&source, &target] {
            db.conn()
                .execute(
                    "INSERT INTO ui_state(scope,key,value) VALUES('sidebar','collapse:app','1')",
                    [],
                )
                .unwrap();
            db.conn()
                .execute(
                    "INSERT INTO session_state(session_name,pin_state,updated_at)
                     VALUES('default','[\"app\"]',1)",
                    [],
                )
                .unwrap();
        }

        let bundle = source
            .migration_snapshot("default", "target", "default", "/w")
            .unwrap();
        assert_eq!(bundle.ui_state.len(), 1);
        assert!(bundle.pin_state.is_some());
        let target_state = target.migration_target_snapshot("default", "/w").unwrap();
        let plan = plan_migration(bundle.clone(), target_state, HistoryPolicy::Drop)
            .expect("identical rows are not a conflicting prior import");
        assert!(!plan.resumed);
        let imported = target.import_migration(&plan).unwrap();
        assert_eq!(imported.counts.tab_groups, 1);
        assert!(target.confirm_migration(&plan).unwrap());
        assert!(source.cleanup_migration(&bundle).unwrap().source_deleted);
    }

    #[test]
    fn cleanup_refuses_source_rows_changed_after_snapshot() {
        let source = Db::open_memory().unwrap();
        source
            .conn()
            .execute(
                "INSERT INTO worktrees(worktree,session_name,tab_name,repo_path,branch,agent,created_at,location,position)
                 VALUES('/w','default','tab','/repo','feature','agent',1,'',0)",
                [],
            )
            .unwrap();
        let bundle = source
            .migration_snapshot("default", "target", "default", "/w")
            .unwrap();
        source
            .conn()
            .execute(
                "UPDATE worktrees SET branch='newer' WHERE worktree='/w'",
                [],
            )
            .unwrap();

        let error = source.cleanup_migration(&bundle).unwrap_err();
        assert!(error.to_string().contains("changed after preflight"));
        let remaining: i64 = source
            .conn()
            .query_row(
                "SELECT count(*) FROM worktrees WHERE worktree='/w'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 1);
    }

    #[test]
    fn cleanup_ignores_dead_sidebar_rows_when_the_bundle_excluded_them() {
        let source = Db::open_memory().unwrap();
        source
            .conn()
            .execute_batch(
                "INSERT INTO tab_groups(session_name,name,kind,worktree,ordinal,active_tab)
                   VALUES('default','g','worktree','/w',0,0);
                 INSERT INTO ui_state(scope,key,value) VALUES
                   ('sidebar','collapse:g','1'),('sidebar','pin:g','1');",
            )
            .unwrap();
        let mut bundle = source
            .migration_snapshot("default", "target", "default", "/w")
            .unwrap();
        assert_eq!(
            bundle.ui_state.len(),
            2,
            "the snapshot selects the group's rows"
        );

        // Without the marker, a bundle whose sidebar rows were dropped no
        // longer matches the source and cleanup refuses.
        bundle.ui_state.clear();
        let error = source.cleanup_migration(&bundle).unwrap_err();
        assert!(error.to_string().contains("changed after preflight"));

        // With it (the profile's pins live in client preferences), cleanup
        // removes the group and leaves the dead rows alone.
        bundle.ui_state_in_prefs = true;
        source.cleanup_migration(&bundle).unwrap();
        let (groups, rows): (i64, i64) = source
            .conn()
            .query_row(
                "SELECT (SELECT count(*) FROM tab_groups), (SELECT count(*) FROM ui_state)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((groups, rows), (0, 2));
    }

    #[test]
    fn import_rechecks_target_conflicts_inside_write_transaction() {
        let source = Db::open_memory().unwrap();
        let target = Db::open_memory().unwrap();
        source
            .conn()
            .execute(
                "INSERT INTO tab_groups(session_name,name,kind,worktree,ordinal,active_tab)
                 VALUES('default','g','worktree','/w',0,0)",
                [],
            )
            .unwrap();
        let bundle = source
            .migration_snapshot("default", "target", "default", "/w")
            .unwrap();
        let plan = plan_migration(
            bundle,
            target.migration_target_snapshot("default", "/w").unwrap(),
            HistoryPolicy::Include,
        )
        .unwrap();

        // Simulate a target writer winning after read-only preflight but
        // before this command obtains the target write transaction.
        target
            .conn()
            .execute(
                "INSERT INTO tab_groups(session_name,name,kind,worktree,ordinal,active_tab)
                 VALUES('default','g','worktree','/other',9,0)",
                [],
            )
            .unwrap();

        let error = target.import_migration(&plan).unwrap_err();
        assert!(error.to_string().contains("target group conflicts"));
        let existing: String = target
            .conn()
            .query_row(
                "SELECT worktree FROM tab_groups WHERE session_name='default' AND name='g'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(existing, "/other");
    }

    #[test]
    fn db_import_parks_active_dispatches_and_drops_source_paths() {
        let source = Db::open_memory().unwrap();
        let target = Db::open_memory().unwrap();
        source
            .conn()
            .execute(
                "INSERT INTO agent_dispatches
                   (issue_id,worktree_path,agent_name,dispatched_at_ms,status,artifact_path,chunk_path,note,session_id)
                 VALUES('THE-1144','/park','agent',1,'running','/src/a.md','/src/c.md','n','source-session')",
                [],
            )
            .unwrap();
        source
            .conn()
            .execute(
                "INSERT INTO agent_dispatches
                   (issue_id,worktree_path,agent_name,dispatched_at_ms,status,artifact_path)
                 VALUES('THE-1145','/park','agent',2,'done','/src/d.md')",
                [],
            )
            .unwrap();

        let bundle = source
            .migration_snapshot("default", "target", "default", "/park")
            .unwrap();
        let plan = plan_migration(
            bundle.clone(),
            target
                .migration_target_snapshot("default", "/park")
                .unwrap(),
            HistoryPolicy::Include,
        )
        .unwrap();
        target.import_migration(&plan).unwrap();

        let rows = dispatches_for_worktree(&target, "/park").unwrap();
        assert_eq!(rows.len(), 2);
        let running = rows.iter().find(|row| row.issue_id == "THE-1144").unwrap();
        assert_eq!(running.status, "abandoned");
        assert_eq!(
            running.note.as_deref(),
            Some("[migrated while running: not resumed] n")
        );
        let done = rows.iter().find(|row| row.issue_id == "THE-1145").unwrap();
        assert_eq!(done.status, "done");
        assert!(
            rows.iter()
                .all(|row| row.artifact_path.is_none() && row.chunk_path.is_none())
        );
        assert!(target.confirm_migration(&plan).unwrap());
        assert_eq!(
            target.import_migration(&plan).unwrap().counts,
            MigrationCounts::default()
        );
        source.cleanup_migration(&bundle).unwrap();
    }

    /// Holds the target's write lock until SQLite reports that the import
    /// connection is waiting for it, then releases the writer.
    fn import_racing_a_target_writer(dir: &std::path::Path) -> Result<MigrationImportResult> {
        let source = Db::open_memory().unwrap();
        source
            .conn()
            .execute(
                "INSERT INTO tab_groups(session_name,name,kind,worktree,ordinal,active_tab)
                 VALUES('default','g','worktree','/w',0,0)",
                [],
            )
            .unwrap();
        let path = dir.join("target.db");
        let mut target = Db::open_at(&path).unwrap();
        let bundle = source
            .migration_snapshot("default", "target", "default", "/w")
            .unwrap();
        let plan = plan_migration(
            bundle,
            target.migration_target_snapshot("default", "/w").unwrap(),
            HistoryPolicy::Include,
        )
        .unwrap();

        let writer = rusqlite::Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        writer
            .execute(
                "INSERT INTO ui_state(scope,key,value) VALUES('panel','unrelated','1')",
                [],
            )
            .unwrap();
        static IMPORT_BUSY_SEEN: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        IMPORT_BUSY_SEEN.store(false, std::sync::atomic::Ordering::Release);
        fn note_import_busy(_: i32) -> bool {
            IMPORT_BUSY_SEEN.store(true, std::sync::atomic::Ordering::Release);
            true
        }
        target.conn_mut().busy_handler(Some(note_import_busy))?;
        let importer = std::thread::spawn(move || target.import_migration(&plan));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !IMPORT_BUSY_SEEN.load(std::sync::atomic::Ordering::Acquire)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let contention_seen = IMPORT_BUSY_SEEN.load(std::sync::atomic::Ordering::Acquire);
        writer.execute_batch("COMMIT")?;
        let result = importer.join().expect("import worker must not panic");
        assert!(
            contention_seen,
            "import never attempted its write transaction"
        );
        result
    }

    #[test]
    fn import_waits_for_a_concurrent_target_writer_instead_of_failing() {
        let dir = tempfile::tempdir().unwrap();
        let imported = import_racing_a_target_writer(dir.path())
            .expect("an unrelated concurrent target write must not fail the import");
        assert_eq!(imported.counts.tab_groups, 1);
    }

    #[test]
    fn cleanup_waits_for_a_concurrent_source_writer_before_deleting_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.db");
        let mut source = Db::open_at(&path).unwrap();
        source
            .conn()
            .execute(
                "INSERT INTO tab_groups(session_name,name,kind,worktree,ordinal,active_tab)
                 VALUES('default','g','worktree','/w',0,0)",
                [],
            )
            .unwrap();
        let bundle = source
            .migration_snapshot("default", "target", "default", "/w")
            .unwrap();

        let writer = rusqlite::Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        writer
            .execute(
                "INSERT INTO ui_state(scope,key,value) VALUES('panel','unrelated','1')",
                [],
            )
            .unwrap();
        static CLEANUP_BUSY_SEEN: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        CLEANUP_BUSY_SEEN.store(false, std::sync::atomic::Ordering::Release);
        fn note_cleanup_busy(_: i32) -> bool {
            CLEANUP_BUSY_SEEN.store(true, std::sync::atomic::Ordering::Release);
            true
        }
        source
            .conn_mut()
            .busy_handler(Some(note_cleanup_busy))
            .unwrap();
        let cleanup = std::thread::spawn(move || source.cleanup_migration(&bundle));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !CLEANUP_BUSY_SEEN.load(std::sync::atomic::Ordering::Acquire)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let contention_seen = CLEANUP_BUSY_SEEN.load(std::sync::atomic::Ordering::Acquire);
        writer.execute_batch("COMMIT").unwrap();
        let cleaned = cleanup
            .join()
            .expect("cleanup worker must not panic")
            .unwrap();
        assert!(
            contention_seen,
            "cleanup never attempted its write transaction"
        );
        assert!(cleaned.source_deleted);
        assert_eq!(cleaned.counts.tab_groups, 1);

        let remaining: i64 = Db::open_at(&path)
            .unwrap()
            .conn()
            .query_row(
                "SELECT count(*) FROM tab_groups WHERE session_name='default' AND name='g'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);
    }

    /// Imports one source dispatch row (raw INSERT of `columns`/`values`) and
    /// returns the target row's `dispatch_kind`.
    fn imported_dispatch_kind(columns: &str, values: &str) -> Option<String> {
        let source = Db::open_memory().unwrap();
        let target = Db::open_memory().unwrap();
        source
            .conn()
            .execute(
                &format!(
                    "INSERT INTO agent_dispatches
                       (issue_id,worktree_path,agent_name,dispatched_at_ms,status{columns})
                     VALUES('THE-1935','/park','agent',1,'done'{values})"
                ),
                [],
            )
            .unwrap();
        let bundle = source
            .migration_snapshot("default", "target", "default", "/park")
            .unwrap();
        let plan = plan_migration(
            bundle,
            target
                .migration_target_snapshot("default", "/park")
                .unwrap(),
            HistoryPolicy::Include,
        )
        .unwrap();
        target.import_migration(&plan).unwrap();
        target
            .conn()
            .query_row(
                "SELECT dispatch_kind FROM agent_dispatches WHERE issue_id='THE-1935'",
                [],
                |r| r.get::<_, Option<String>>(0),
            )
            .unwrap()
    }

    #[test]
    fn import_stage_row_without_artifact_is_legacy_held_dispatch_kind() {
        // Source artifact paths are dropped on import, so a stage row lands
        // with no artifact: it must be held, never assumed plain.
        let kind = imported_dispatch_kind(",stage", ",'review'");
        assert_eq!(kind.as_deref(), Some("legacy_held"));
    }

    #[test]
    fn import_plain_row_gets_plain_dispatch_kind() {
        let kind = imported_dispatch_kind("", "");
        assert_eq!(kind.as_deref(), Some("plain"));
    }

    fn multi_row_source() -> (Db, MigrationBundle) {
        let source = Db::open_memory().unwrap();
        source
            .conn()
            .execute(
                "INSERT INTO worktrees(worktree,session_name,tab_name,repo_path,branch,agent,created_at,location,position)
                 VALUES('/history','source','tab','/repo','feature','agent',1,'',3)",
                [],
            )
            .unwrap();
        for index in 0..2 {
            source
                .conn()
                .execute(
                    "INSERT INTO tab_groups(session_name,name,kind,worktree,ordinal,active_tab)
                     VALUES('source',?1,'branch','/history',?2,0)",
                    params![format!("g{index}"), index],
                )
                .unwrap();
            source
                .conn()
                .execute(
                    "INSERT INTO group_tabs(session_name,group_name,ordinal,title,pane_tree,pane_cwds,pane_cmds,scrollback_snapshot)
                     VALUES('source',?1,0,'tab','{}','{}','cmd','')",
                    params![format!("g{index}")],
                )
                .unwrap();
            source
                .conn()
                .execute(
                    "INSERT INTO agent_dispatches(issue_id,worktree_path,agent_name,dispatched_at_ms,status,note,report)
                     VALUES(?1,'/history','agent',1,'running','note','report')",
                    params![format!("THE-{index}")],
                )
                .unwrap();
            let dispatch_id = source.conn().last_insert_rowid();
            source
                .conn()
                .execute(
                    "INSERT INTO agent_dispatch_notes(dispatch_id,created_at_ms,text)
                     VALUES(?1,2,'progress')",
                    params![dispatch_id],
                )
                .unwrap();
            source
                .conn()
                .execute(
                    "INSERT INTO ui_state(scope,key,value) VALUES('sidebar',?1,'true')",
                    params![format!("collapse:g{index}")],
                )
                .unwrap();
        }
        let bundle = source
            .migration_snapshot("source", "target", "source", "/history")
            .unwrap();
        (source, bundle)
    }

    #[test]
    fn notes_for_dispatches_prepares_query_once() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let mut db = Db::open_memory().unwrap();
        let mut ids = Vec::new();
        for index in 0..3 {
            db.conn()
                .execute(
                    "INSERT INTO agent_dispatches(issue_id,worktree_path,agent_name,dispatched_at_ms,status)
                     VALUES(?1,'/wt','agent',1,'running')",
                    params![format!("THE-{index}")],
                )
                .unwrap();
            let id = db.conn().last_insert_rowid();
            db.conn()
                .execute(
                    "INSERT INTO agent_dispatch_notes(dispatch_id,created_at_ms,text)
                     VALUES(?1,2,'n')",
                    params![id],
                )
                .unwrap();
            ids.push(id);
        }
        let reads = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&reads);
        db.conn_mut()
            .authorizer(Some(move |ctx: AuthContext<'_>| {
                if let AuthAction::Read {
                    table_name: "agent_dispatch_notes",
                    column_name: "text",
                } = ctx.action
                {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                Authorization::Allow
            }))
            .unwrap();

        let notes = notes_for_dispatches(&db, &ids).unwrap();
        assert_eq!(notes.len(), 3);
        assert_eq!(
            reads.load(Ordering::SeqCst),
            1,
            "notes query should be prepared once for all dispatches"
        );
    }

    #[test]
    fn import_migration_prepares_row_inserts_once() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::collections::BTreeMap;
        use std::sync::{Arc, Mutex};

        let (_source, bundle) = multi_row_source();
        let mut target = Db::open_memory().unwrap();
        let plan = plan_migration(
            bundle,
            target
                .migration_target_snapshot("source", "/history")
                .unwrap(),
            HistoryPolicy::Include,
        )
        .unwrap();
        let counts = Arc::new(Mutex::new(BTreeMap::<String, usize>::new()));
        let log = Arc::clone(&counts);
        target
            .conn_mut()
            .authorizer(Some(move |ctx: AuthContext<'_>| {
                if let AuthAction::Insert { table_name } = ctx.action
                    && matches!(
                        table_name,
                        "tab_groups"
                            | "group_tabs"
                            | "ui_state"
                            | "agent_dispatches"
                            | "agent_dispatch_notes"
                    )
                {
                    *log.lock().unwrap().entry(table_name.to_string()).or_default() += 1;
                }
                Authorization::Allow
            }))
            .unwrap();

        target.import_migration(&plan).unwrap();
        let counts = counts.lock().unwrap();
        for table in [
            "tab_groups",
            "group_tabs",
            "ui_state",
            "agent_dispatches",
            "agent_dispatch_notes",
        ] {
            assert_eq!(
                counts.get(table).copied(),
                Some(1),
                "{table} insert should be prepared once per import"
            );
        }
        let snapshot = target
            .migration_target_snapshot("source", "/history")
            .unwrap();
        assert_eq!(snapshot.groups.len(), 2);
        assert!(snapshot.groups.iter().all(|group| group.tabs.len() == 1));
    }

    #[test]
    fn cleanup_migration_prepares_row_deletes_once() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::collections::BTreeMap;
        use std::sync::{Arc, Mutex};

        let (mut source, bundle) = multi_row_source();
        let counts = Arc::new(Mutex::new(BTreeMap::<String, usize>::new()));
        let log = Arc::clone(&counts);
        source
            .conn_mut()
            .authorizer(Some(move |ctx: AuthContext<'_>| {
                if let AuthAction::Delete { table_name } = ctx.action
                    && matches!(
                        table_name,
                        "tab_groups"
                            | "group_tabs"
                            | "ui_state"
                            | "agent_dispatches"
                            | "agent_dispatch_notes"
                    )
                {
                    *log.lock().unwrap().entry(table_name.to_string()).or_default() += 1;
                }
                Authorization::Allow
            }))
            .unwrap();

        let cleaned = source.cleanup_migration(&bundle).unwrap();
        assert!(cleaned.source_deleted);
        let counts = counts.lock().unwrap();
        for table in [
            "tab_groups",
            "group_tabs",
            "ui_state",
            "agent_dispatches",
            "agent_dispatch_notes",
        ] {
            assert_eq!(
                counts.get(table).copied(),
                Some(1),
                "{table} delete should be prepared once per cleanup"
            );
        }
    }
}
