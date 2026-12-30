//! Daemon epochs on the dispatch roster (THE-4042).
//!
//! A daemon session dies with the daemon process that owns its PTY, but only
//! that process can record the worker's exit. A crash, upgrade or reboot
//! therefore used to leave every running row without an exit stamp, and a
//! missing stamp reads as "live". Each daemon mints an epoch at start and
//! writes it on the runs it hosts, so a later daemon can tell a run whose
//! owner is gone from one it knows nothing about.

use crate::db::Db;
use crate::issue::{AgentDispatchStatus, DispatchRunRef};
use crate::pipeline_reap::{EpochVerdict, classify_epoch};
use crate::store::DaemonRow;
use crate::util;
use anyhow::Result;
use std::collections::HashSet;

/// The note written on a slot-holding row whose worker died with its daemon.
pub const DAEMON_RESTART_NOTE: &str = "daemon restarted; worker lost";

/// The first turn a resumed worker gets after its daemon was lost.
const RESTART_NUDGE: &str =
    "The daemon restarted and interrupted you; continue where you left off.";

/// Longest resume text put in a note, so it always fits beside the reason.
const RESUME_TEXT_MAX_CHARS: usize = crate::pipeline_report::NOTE_MAX_CHARS / 2;

/// `note`, extended with the [`Db::dispatch_resume_command`] text, if any.
pub fn note_with_resume(note: &str, resume: Option<&str>) -> String {
    match resume {
        Some(resume) => format!("{note}; {resume}"),
        None => note.to_string(),
    }
}

/// What one [`Db::reconcile_dispatch_epochs`] pass changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EpochReconcile {
    /// Rows hosted by the calling daemon that had no epoch and now carry its own.
    pub claimed: Vec<i64>,
    /// Rows stamped exited because the daemon that hosted them is gone.
    pub orphaned: Vec<i64>,
}

impl Db {
    /// The daemon epoch recorded on a row's current run, if any.
    pub fn dispatch_daemon_epoch(&self, id: i64) -> Result<Option<String>> {
        use rusqlite::OptionalExtension as _;
        Ok(self
            .conn()
            .query_row(
                "SELECT daemon_epoch FROM agent_dispatches WHERE id=?1",
                [id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// How to resume exactly the conversation of the run `run` identifies, as
    /// note text ending in a command, or `None` when its native session id was
    /// never recorded or the row moved to another run (THE-4640). The command
    /// goes through `session open`, so the resumed worker gets the sandbox and
    /// credentials of a normal launch: those of the worktree's current env and
    /// the agent's current config, which may have changed since the lost run.
    pub fn dispatch_resume_command(&self, run: &DispatchRunRef) -> Result<Option<String>> {
        Self::resume_command_on(self.conn(), run)
    }

    fn resume_command_on(
        conn: &rusqlite::Connection,
        run: &DispatchRunRef,
    ) -> Result<Option<String>> {
        use rusqlite::OptionalExtension as _;
        let text = |value: Option<String>| value.filter(|value| !value.trim().is_empty());
        let recorded = conn
            .query_row(
                "SELECT agent_name, worktree_path, native_session_id, stage, \
                        launch_backend, launch_env \
                 FROM agent_dispatches \
                 WHERE id=?1 AND COALESCE(session_id,'')=?2 AND run_gen=?3",
                rusqlite::params![run.id, run.session_id, run.run_gen],
                |row| {
                    Ok((
                        text(row.get(0)?),
                        text(row.get(1)?),
                        text(row.get(2)?),
                        text(row.get(3)?),
                        text(row.get(4)?),
                        text(row.get(5)?),
                    ))
                },
            )
            .optional()?;
        let Some((Some(agent), Some(worktree), Some(native), stage, backend, env)) = recorded
        else {
            return Ok(None);
        };
        if !crate::harness::session_id_ok(&native) {
            return Ok(None);
        }
        let mut resume = String::from("resume");
        if let Some(env) = env {
            resume.push_str(&format!(" (launched in env {env})"));
        }
        resume.push_str(": thegn session open");
        let flags = [
            ("--agent", Some(agent)),
            ("--stage", stage),
            ("--backend", backend),
            ("--worktree", Some(worktree)),
            ("--resume", Some(native)),
            ("--prompt", Some(RESTART_NUDGE.to_string())),
        ];
        for (flag, value) in flags {
            if let Some(value) = value {
                resume.push_str(&format!(" {flag} {}", util::sh_quote(&value)));
            }
        }
        Ok((resume.chars().count() <= RESUME_TEXT_MAX_CHARS).then_some(resume))
    }

    /// Reconcile every active, unexited run with the daemon that hosts it.
    ///
    /// `own_epoch` is the calling daemon's epoch, `live_epochs` the epochs of
    /// other daemons known to be running on this database, and `live_sessions`
    /// the caller's own live sessions. A run published by another process (the
    /// CLI's `--track`) has no epoch until this pass claims it for the daemon
    /// that holds its session. A run whose epoch belongs to a daemon that is
    /// gone gets an exit stamp without a code: the worker's exit was never
    /// observed.
    ///
    /// Every write is a compare-and-set on the run, its status and the epoch
    /// that was read, so a relaunch or a supervisor verdict that lands in
    /// between wins. A parked row (`waiting_human`, `pr_open`) keeps its note,
    /// because that note is the reason it is parked.
    pub fn reconcile_dispatch_epochs(
        &self,
        own_epoch: &str,
        live_epochs: &HashSet<String>,
        live_sessions: &HashSet<String>,
    ) -> Result<EpochReconcile> {
        let mut outcome = EpochReconcile::default();
        if own_epoch.is_empty() {
            return Ok(outcome);
        }
        // Acquire the write reservation before reading candidates. Daemon
        // registration and run publication use the same SQLite database, so
        // a sibling cannot register between the owner snapshot and our CAS.
        let tx = rusqlite::Transaction::new_unchecked(
            self.conn(),
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let mut registered_epochs = live_epochs.clone();
        {
            // The host supplied process-verified epochs from its earlier
            // registry read. Add fresh registrations observed after that read
            // while holding the write reservation; old crashed rows must not
            // keep protecting workers forever.
            let cutoff = util::now_ms().saturating_sub(60_000);
            let mut stmt =
                tx.prepare("SELECT daemon_id, pid FROM daemons WHERE heartbeat_at >= ?1")?;
            let rows = stmt.query_map([cutoff], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?;
            let own_pid = std::process::id();
            for row in rows {
                let (daemon_id, pid) = row?;
                // A fresh heartbeat under our own pid is a predecessor's
                // leftover; the heartbeat alone vouches for any other pid.
                if DaemonRow::other_process_alive(pid, own_pid, |_| true) {
                    registered_epochs.insert(daemon_id);
                }
            }
        }
        for (run, status, epoch) in Self::unexited_epoch_runs(&tx)? {
            let verdict = classify_epoch(
                epoch.as_deref(),
                own_epoch,
                &registered_epochs,
                live_sessions.contains(&run.session_id),
            );
            match verdict {
                EpochVerdict::Claim => {
                    let changed = tx.execute(
                        "UPDATE agent_dispatches SET daemon_epoch=?1 \
                         WHERE id=?2 AND session_id=?3 AND run_gen=?4 AND daemon_epoch IS NULL",
                        rusqlite::params![own_epoch, run.id, run.session_id, run.run_gen],
                    )?;
                    if changed != 0 {
                        outcome.claimed.push(run.id);
                    }
                }
                EpochVerdict::Orphaned => {
                    if Self::stamp_orphaned_run(&tx, &run, status, epoch.as_deref())? {
                        outcome.orphaned.push(run.id);
                    }
                }
                EpochVerdict::Keep => {}
            }
        }
        tx.commit()?;
        Ok(outcome)
    }

    /// Active runs with a session and no exit stamp. Cloud workers are left
    /// out: their provider, not a local daemon, owns their liveness.
    fn unexited_epoch_runs(
        conn: &rusqlite::Connection,
    ) -> Result<Vec<(DispatchRunRef, AgentDispatchStatus, Option<String>)>> {
        let mut stmt = conn.prepare(
            "SELECT id, issue_id, session_id, run_gen, status, daemon_epoch \
             FROM agent_dispatches \
             WHERE status IN (?1, ?2, ?3, ?4, ?5) \
               AND COALESCE(session_id,'') <> '' \
               AND exit_code IS NULL AND exited_at_ms IS NULL \
               AND COALESCE(task_kind,'') <> 'cloud_worker' \
             ORDER BY id",
        )?;
        let rows = stmt.query_map(
            [
                AgentDispatchStatus::Queued.as_str(),
                AgentDispatchStatus::Spawning.as_str(),
                AgentDispatchStatus::Running.as_str(),
                AgentDispatchStatus::WaitingHuman.as_str(),
                AgentDispatchStatus::PrOpen.as_str(),
            ],
            |row| {
                Ok((
                    DispatchRunRef {
                        id: row.get(0)?,
                        issue_id: row.get(1)?,
                        session_id: row.get(2)?,
                        run_gen: row.get(3)?,
                    },
                    AgentDispatchStatus::parse(&row.get::<_, String>(4)?),
                    row.get(5)?,
                ))
            },
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn stamp_orphaned_run(
        tx: &rusqlite::Transaction<'_>,
        run: &DispatchRunRef,
        status: AgentDispatchStatus,
        epoch: Option<&str>,
    ) -> Result<bool> {
        let note = if status.holds_slot() {
            let resume = Self::resume_command_on(tx, run)?;
            Some(note_with_resume(DAEMON_RESTART_NOTE, resume.as_deref()))
        } else {
            None
        };
        let now = util::now_ms();
        let changed = tx.execute(
            "UPDATE agent_dispatches \
             SET exited_at_ms=?1, exit_code=NULL, note=COALESCE(?2, note) \
             WHERE id=?3 AND session_id=?4 AND run_gen=?5 AND status=?6 \
               AND daemon_epoch IS ?7 \
               AND exit_code IS NULL AND exited_at_ms IS NULL",
            rusqlite::params![
                now,
                note,
                run.id,
                run.session_id,
                run.run_gen,
                status.as_str(),
                epoch
            ],
        )?;
        if changed != 0
            && let Some(note) = note
        {
            tx.execute(
                "INSERT INTO agent_dispatch_notes (dispatch_id, created_at_ms, text) VALUES (?1, ?2, ?3)",
                rusqlite::params![run.id, now, note],
            )?;
        }
        Ok(changed != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::issue::NewDispatch;
    use crate::pipeline_run::{RowLiveness, row_liveness};
    use crate::store::NotificationStore as _;
    use AgentDispatchStatus as S;

    fn set(items: &[&str]) -> HashSet<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    /// A row whose session `session` was bound by the daemon `epoch`.
    fn hosted(db: &Db, session: &str, epoch: Option<&str>, status: S) -> i64 {
        let issue = format!("linear:{session}");
        let id = db
            .put_agent_dispatch(NewDispatch::new(&issue, "/wt/a", "worker"))
            .unwrap();
        assert!(
            db.bind_dispatch_session_in_epoch(id, session, epoch)
                .unwrap()
        );
        db.update_dispatch_status(id, status).unwrap();
        id
    }

    #[test]
    fn an_absent_session_of_a_gone_daemon_is_stamped_exited() {
        let db = Db::open_memory().unwrap();
        let id = hosted(&db, "s1", Some("old"), S::Running);
        let before = db.get_dispatch(id).unwrap().unwrap();
        assert_eq!(row_liveness(&before, 1), RowLiveness::Live);

        let out = db
            .reconcile_dispatch_epochs("new", &set(&[]), &set(&[]))
            .unwrap();
        assert_eq!(out.orphaned, vec![id]);
        let row = db.get_dispatch(id).unwrap().unwrap();
        assert_eq!(row.exit_code, None);
        assert!(row.exited_at_ms.is_some());
        assert_eq!(row.status, S::Running, "the classifier closes it, not us");
        assert_eq!(row.note.as_deref(), Some(DAEMON_RESTART_NOTE));
        assert_eq!(db.dispatch_notes(id, None, 0).unwrap().len(), 1);
        assert!(matches!(
            row_liveness(&row, i64::MAX),
            RowLiveness::ExitedUnverified {
                exit_code: None,
                ..
            }
        ));

        let again = db
            .reconcile_dispatch_epochs("new", &set(&[]), &set(&[]))
            .unwrap();
        assert_eq!(again, EpochReconcile::default(), "stamped once");
    }

    /// THE-4640: the launch facts recorded while the worker ran survive the CLI
    /// publishing the same session, and a later daemon turns them into an exact
    /// resume command. Another session's publication drops them.
    #[test]
    fn an_orphaned_run_with_a_recorded_launch_is_noted_with_its_resume_command() {
        let db = Db::open_memory().unwrap();
        let id = hosted(&db, "s1", Some("old"), S::Spawning);
        let run = db.dispatch_run_ref(id).unwrap().unwrap();
        assert_eq!(db.dispatch_resume_command(&run).unwrap(), None);
        assert!(
            db.record_dispatch_launch(&run, "native-1", Some("claude-a"), Some("box"))
                .unwrap()
        );
        db.publish_dispatch_run(id, "s1", "a.md").unwrap();
        assert_eq!(
            db.dispatch_resume_command(&run).unwrap(),
            None,
            "a replaced generation names nothing"
        );

        let out = db
            .reconcile_dispatch_epochs("new", &set(&[]), &set(&[]))
            .unwrap();
        assert_eq!(out.orphaned, vec![id]);
        let note = db.get_dispatch(id).unwrap().unwrap().note.unwrap();
        assert_eq!(
            note,
            "daemon restarted; worker lost; resume (launched in env box): thegn session open \
             --agent worker --backend claude-a --worktree /wt/a --resume native-1 --prompt \
             'The daemon restarted and interrupted you; continue where you left off.'"
        );

        let moved = hosted(&db, "s2", Some("old"), S::Spawning);
        let run = db.dispatch_run_ref(moved).unwrap().unwrap();
        assert!(db.set_dispatch_native_session(&run, "native-2").unwrap());
        db.publish_dispatch_run(moved, "s3", "a.md").unwrap();
        let run = db.dispatch_run_ref(moved).unwrap().unwrap();
        assert_eq!(db.dispatch_resume_command(&run).unwrap(), None);
    }

    #[test]
    fn a_live_session_with_a_foreign_epoch_is_untouched() {
        let db = Db::open_memory().unwrap();
        let id = hosted(&db, "s1", Some("old"), S::Running);
        let out = db
            .reconcile_dispatch_epochs("new", &set(&[]), &set(&["s1"]))
            .unwrap();
        assert_eq!(out, EpochReconcile::default());
        let row = db.get_dispatch(id).unwrap().unwrap();
        assert_eq!((row.exit_code, row.exited_at_ms), (None, None));
        assert_eq!(row.note, None);
        assert_eq!(
            db.dispatch_daemon_epoch(id).unwrap().as_deref(),
            Some("old")
        );
    }

    #[test]
    fn a_sibling_registered_on_another_connection_is_seen_during_reconcile() {
        use crate::store::ControlStore as _;

        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("thegn.db");
        let publisher = Db::open_at(&path).unwrap();
        let reconciler = Db::open_at(&path).unwrap();
        let id = hosted(&publisher, "s-sibling", Some("sibling"), S::Running);
        publisher
            .put_daemon(&DaemonRow {
                daemon_id: "sibling".into(),
                pid: i64::from(std::process::id()) + 1,
                scope: "test".into(),
                endpoint: "test".into(),
                tcp_addr: None,
                control_origin: None,
                hostname: "example-host".into(),
                version: "test".into(),
                started_at: util::now_ms(),
                heartbeat_at: util::now_ms(),
            })
            .unwrap();

        // The caller's earlier registry snapshot is deliberately empty. The
        // reconciliation transaction must see this later registration itself.
        let out = reconciler
            .reconcile_dispatch_epochs("new", &set(&[]), &set(&[]))
            .unwrap();
        assert_eq!(out, EpochReconcile::default());
        assert_eq!(
            publisher.get_dispatch(id).unwrap().unwrap().exited_at_ms,
            None
        );
    }

    #[test]
    fn own_live_sibling_and_unknown_epochs_are_never_orphaned() {
        let db = Db::open_memory().unwrap();
        let own = hosted(&db, "s-own", Some("new"), S::Running);
        let sibling = hosted(&db, "s-sibling", Some("other"), S::Running);
        let unknown = hosted(&db, "s-unknown", None, S::Running);
        let out = db
            .reconcile_dispatch_epochs("new", &set(&["other"]), &set(&[]))
            .unwrap();
        assert_eq!(out, EpochReconcile::default());
        for id in [own, sibling, unknown] {
            assert_eq!(db.get_dispatch(id).unwrap().unwrap().exited_at_ms, None);
        }
    }

    #[test]
    fn an_unclaimed_run_is_claimed_by_the_daemon_that_holds_its_session() {
        let db = Db::open_memory().unwrap();
        let id = hosted(&db, "s1", None, S::Running);
        let out = db
            .reconcile_dispatch_epochs("first", &set(&[]), &set(&["s1"]))
            .unwrap();
        assert_eq!(out.claimed, vec![id]);
        let out = db
            .reconcile_dispatch_epochs("second", &set(&[]), &set(&[]))
            .unwrap();
        assert_eq!(out.orphaned, vec![id]);
    }

    #[test]
    fn a_parked_orphan_keeps_the_note_that_says_why_it_is_parked() {
        let db = Db::open_memory().unwrap();
        let id = hosted(&db, "s1", Some("old"), S::WaitingHuman);
        db.stamp_dispatch_note(id, "needs a decision").unwrap();
        let out = db
            .reconcile_dispatch_epochs("new", &set(&[]), &set(&[]))
            .unwrap();
        assert_eq!(out.orphaned, vec![id]);
        let row = db.get_dispatch(id).unwrap().unwrap();
        assert!(row.exited_at_ms.is_some());
        assert_eq!(row.note.as_deref(), Some("needs a decision"));
    }

    #[test]
    fn terminal_and_already_exited_rows_are_not_candidates() {
        let db = Db::open_memory().unwrap();
        let done = hosted(&db, "s-done", Some("old"), S::Done);
        let exited = hosted(&db, "s-exited", Some("old"), S::Running);
        let run = db.dispatch_run_ref(exited).unwrap().unwrap();
        db.stamp_dispatch_exit(&run, Some(3)).unwrap();
        let out = db
            .reconcile_dispatch_epochs("new", &set(&[]), &set(&[]))
            .unwrap();
        assert_eq!(out, EpochReconcile::default());
        assert_eq!(db.get_dispatch(done).unwrap().unwrap().exited_at_ms, None);
        assert_eq!(
            db.get_dispatch(exited).unwrap().unwrap().exit_code,
            Some(3),
            "the observed code survives"
        );
    }

    #[test]
    fn a_run_republished_after_the_read_is_not_stamped() {
        let db = Db::open_memory().unwrap();
        let id = hosted(&db, "s1", Some("old"), S::Running);
        let stale = db.dispatch_run_ref(id).unwrap().unwrap();
        db.update_dispatch_status(id, S::Spawning).unwrap();
        assert!(
            db.compare_and_set_dispatch_retry_run_in_epoch(
                id,
                S::Spawning,
                "s2",
                "a.md",
                Some("new"),
            )
            .unwrap()
        );
        let tx = rusqlite::Transaction::new_unchecked(
            db.conn(),
            rusqlite::TransactionBehavior::Immediate,
        )
        .unwrap();
        assert!(!Db::stamp_orphaned_run(&tx, &stale, S::Running, Some("old")).unwrap());
        tx.commit().unwrap();
        assert_eq!(db.get_dispatch(id).unwrap().unwrap().exited_at_ms, None);
        assert_eq!(
            db.dispatch_daemon_epoch(id).unwrap().as_deref(),
            Some("new")
        );
    }

    /// The daemon that hosts a quota retry dies before its first reaper pass
    /// could claim the run.
    #[test]
    fn a_published_retry_is_orphaned_with_its_daemon() {
        let db = Db::open_memory().unwrap();
        let id = hosted(&db, "s1", Some("d1"), S::Running);
        let first = db.dispatch_run_ref(id).unwrap().unwrap();
        let reserved = db
            .reserve_dispatch_retry(&first, Some(1), "retrying")
            .unwrap()
            .expect("reserved");
        assert!(
            db.bind_dispatch_session_in_epoch(id, "s2", Some("d1"))
                .unwrap()
        );
        let run = db
            .publish_dispatch_retry(&reserved, "s2")
            .unwrap()
            .expect("published");
        assert_eq!(run, db.dispatch_run_ref(id).unwrap().unwrap());
        assert_eq!(db.dispatch_daemon_epoch(id).unwrap().as_deref(), Some("d1"));
        assert_eq!(db.get_dispatch(id).unwrap().unwrap().exited_at_ms, None);

        let out = db
            .reconcile_dispatch_epochs("d2", &set(&[]), &set(&[]))
            .unwrap();
        assert_eq!(out.orphaned, vec![id]);
        let row = db.get_dispatch(id).unwrap().unwrap();
        assert!(row.exited_at_ms.is_some());
    }

    #[test]
    fn publication_keeps_the_epoch_of_the_same_session_only() {
        let db = Db::open_memory().unwrap();
        // The daemon binds a stage launch; the CLI then publishes the session.
        let same = hosted(&db, "s1", Some("d1"), S::Spawning);
        db.publish_dispatch_run(same, "s1", "a.md").unwrap();
        assert_eq!(
            db.dispatch_daemon_epoch(same).unwrap().as_deref(),
            Some("d1")
        );
        // Another session's host is unknown until a daemon claims it.
        let other = hosted(&db, "s2", Some("d1"), S::Spawning);
        db.publish_dispatch_run(other, "s3", "a.md").unwrap();
        assert_eq!(db.dispatch_daemon_epoch(other).unwrap(), None);
        let stamped = hosted(&db, "s4", Some("d1"), S::Running);
        db.stamp_dispatch_run(stamped, "s5", "a.md").unwrap();
        assert_eq!(db.dispatch_daemon_epoch(stamped).unwrap(), None);
    }
}
