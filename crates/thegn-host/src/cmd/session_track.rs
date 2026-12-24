//! Roster tracking for a plain `session open`.

use anyhow::Result;
use std::fmt;
use thegn_core::automation_budget::{Budgets, SpawnKind};
use thegn_core::db::{Db, PlainAdmission};
use thegn_core::issue::{AgentDispatchStatus, NewDispatch};
use thegn_core::store::{AutomationStore, NewAutomationRun, NotificationStore};

/// The terminal result recorded for a one-shot integration row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IntegrationOutcome {
    Landed,
    RefusedGate,
}

/// A tracked issue is already occupied by an active dispatch row.
#[derive(Debug)]
pub(crate) struct ActiveDispatchDuplicate(String);

impl fmt::Display for ActiveDispatchDuplicate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ActiveDispatchDuplicate {}

/// Build the plain roster row for an already-open daemon session.
///
/// `issue_id` and `worktree_path` are canonicalized by `insert_and_start`
/// before this mapping is used. Keeping this pure makes the session binding
/// and the non-pipeline shape explicit and directly testable.
pub(crate) fn track_row<'a>(
    issue_id: &'a str,
    worktree_path: &'a str,
    agent_name: &'a str,
    session_id: &'a str,
) -> NewDispatch<'a> {
    NewDispatch {
        issue_id,
        worktree_path,
        agent_name,
        stage: None,
        parent_id: None,
        session_id: Some(session_id),
        artifact_path: None,
        chunk_path: None,
    }
}

/// Canonicalize the identity, insert the plain row, and move it from queued
/// to running. This is the database-only helper used by the host tests and by
/// the opened-session compensation path.
#[cfg(test)]
pub(crate) fn insert_and_start(
    db: &Db,
    issue_id: &str,
    worktree_path: &str,
    agent_name: &str,
    session_id: &str,
) -> Result<i64> {
    insert_and_start_with_status(
        db,
        issue_id,
        worktree_path,
        agent_name,
        session_id,
        start_plain_dispatch,
    )
}

fn start_plain_dispatch(db: &Db, row_id: i64) -> Result<()> {
    db.set_dispatch_status_checked(
        row_id,
        AgentDispatchStatus::Queued,
        AgentDispatchStatus::Running,
        None,
    )
}

/// Record one non-root integration in the plain roster, without making
/// tracking authoritative for Git. A prior row for the same agent is
/// idempotent only when it already has the same terminal outcome; another
/// owner's active row is left untouched rather than creating or changing a
/// dispatch.
pub(crate) fn track_integration(
    db: &Db,
    worktree: &str,
    label: &str,
    agent_name: &str,
    outcome: IntegrationOutcome,
) -> Result<()> {
    let issue_id = integration_issue_id(label);
    let (issue_id, canonical_worktree) =
        crate::cmd::dispatch::dispatch_identity(&issue_id, worktree)?;
    let existing_plain =
        db.latest_plain_dispatch_for_worktree_agent(&canonical_worktree, agent_name)?;
    let active = db.latest_active_dispatch_for_worktree(&canonical_worktree)?;
    let active = active.as_ref();
    if let Some(row) = active {
        let blank_stage = row
            .stage
            .as_deref()
            .is_none_or(|stage| stage.trim().is_empty());
        let kind = db.dispatch_kind(row.id)?;
        if row.agent_name != agent_name
            || !blank_stage
            || !matches!(kind.as_deref(), None | Some("plain"))
        {
            return Ok(());
        }
    }

    let target = match outcome {
        IntegrationOutcome::Landed => AgentDispatchStatus::Landed,
        IntegrationOutcome::RefusedGate => AgentDispatchStatus::Failed,
    };
    if existing_plain
        .as_ref()
        .is_some_and(|row| !row.status.is_active() && row.status == target)
    {
        return Ok(());
    }

    let row_id = if let Some(row) = active {
        row.id
    } else {
        insert_and_start_canonical(
            db,
            &issue_id,
            &canonical_worktree,
            agent_name,
            &format!("{agent_name}-{}", std::process::id()),
            false,
            start_plain_dispatch,
        )?
        .id
    };
    let current = db
        .get_dispatch(row_id)?
        .ok_or_else(|| anyhow::anyhow!("integration tracking row {row_id} disappeared"))?;
    if current.status == AgentDispatchStatus::Queued {
        db.set_dispatch_status_checked(
            row_id,
            AgentDispatchStatus::Queued,
            AgentDispatchStatus::Running,
            None,
        )?;
    }
    db.set_dispatch_status_checked(row_id, AgentDispatchStatus::Running, target, Some(label))
}

/// The roster issue id for an integration of the worktree labelled `label`
/// (its basename). Canonical issue ids refuse whitespace and control
/// characters, which a directory name may legitimately contain, so each such
/// character and colon becomes `-` (THE-3310). For example, `fix login:` tracks
/// as `local:fix-login-` instead of making every land/integrate untrackable.
fn integration_issue_id(label: &str) -> String {
    let key: String = label
        .chars()
        .map(|c| {
            if c.is_whitespace() || c.is_control() || c == ':' {
                '-'
            } else {
                c
            }
        })
        .collect();
    format!("local:{key}")
}

/// Fail closed when `issue_id` already has an active row, or when the active
/// roster exceeds `limit` rows so a duplicate cannot be ruled out.
fn refuse_active_issue(db: &Db, issue_id: &str, limit: usize, supersede_live: bool) -> Result<()> {
    // A row bound to a Lead lease is never superseded, exited or not.
    if let Some((id, lease)) = db.lead_bound_active_dispatch(issue_id)? {
        let message = format!(
            "issue {issue_id} already has an active dispatch row {id} bound to Lead lease {lease}; a row bound to a Lead lease cannot be superseded, so release the lease or close it with `thegn dispatch set-status {id} abandoned --why '<reason>'`"
        );
        return Err(anyhow::Error::new(ActiveDispatchDuplicate(message.clone()))
            .context(crate::PublicRefusal(message)));
    }
    const ACTIVE: [AgentDispatchStatus; 5] = [
        AgentDispatchStatus::Queued,
        AgentDispatchStatus::Spawning,
        AgentDispatchStatus::Running,
        AgentDispatchStatus::WaitingHuman,
        AgentDispatchStatus::PrOpen,
    ];
    let (rows, truncated) = db.list_roster_dispatches_with_status(&ACTIVE, limit)?;
    // A `waiting_human` row whose worker was seen to exit never blocks, and
    // `--supersede` skips every row; the database re-checks both rules (and the
    // Lead-lease exception) inside the admission transaction.
    if let Some(row) = rows.iter().find(|row| {
        thegn_core::pipeline_identity::same_issue(&row.issue_id, issue_id)
            && !(supersede_live
                || (row.status == AgentDispatchStatus::WaitingHuman
                    && (row.exit_code.is_some() || row.exited_at_ms.is_some())))
    }) {
        let message = format!(
            "issue {issue_id} already has an active dispatch row {id} ({status}) whose worker has not been seen to exit; re-run with `thegn agent run --supersede` to abandon row {id} and start a new run, or close it with `thegn dispatch set-status {id} abandoned --why '<reason>'`",
            id = row.id,
            status = row.status.as_str(),
        );
        // Typed for `agent run --json` (`refused.reason = active_dispatch`)
        // and still a public refusal for the terminal.
        return Err(anyhow::Error::new(ActiveDispatchDuplicate(message.clone()))
            .context(crate::PublicRefusal(message)));
    }
    if truncated {
        return Err(crate::public_refusal(format!(
            "more than {limit} active dispatch rows; refusing to track a plain session because a duplicate cannot be ruled out"
        )));
    }
    Ok(())
}

fn duplicate_track_refusal(db: &Db, issue_id: &str, supersede_live: bool) -> anyhow::Error {
    match refuse_active_issue(db, issue_id, Db::ROSTER_ACTIVE_LIMIT, supersede_live) {
        Err(error) => error,
        Ok(()) => crate::public_refusal(format!(
            "issue {issue_id} already has an active dispatch row; finish, fail, or abandon it before tracking another plain session"
        )),
    }
}

/// Fail closed before any session exists when canonicalizing the tracked
/// identity duplicates an issue that already has an active dispatch row
/// (THE-2681). `insert_and_start` re-runs the same gate after the open, so a
/// row admitted in the gap between this check and the session open is still
/// caught and the opened session torn down; the point of the early gate is
/// that the common case — a plain duplicate — is refused without launching
/// (and then killing) a worker.
#[cfg(test)]
pub(crate) fn refuse_duplicate_track(db: &Db, issue_id: &str, worktree_path: &str) -> Result<()> {
    let (issue_id, _) = crate::cmd::dispatch::dispatch_identity(issue_id, worktree_path)?;
    refuse_active_issue(db, &issue_id, Db::ROSTER_ACTIVE_LIMIT, false)
}

/// Atomically reserve a tracked issue before its daemon process is opened.
/// The queued row is an active duplicate gate even if the caller exits before
/// publishing a session id.
pub(crate) fn reserve_track(
    db: &Db,
    issue_id: &str,
    worktree_path: &str,
    agent_name: &str,
    supersede: bool,
) -> Result<PlainAdmission> {
    let (issue_id, worktree_path) =
        crate::cmd::dispatch::dispatch_identity(issue_id, worktree_path)?;
    let row = NewDispatch::new(&issue_id, &worktree_path, agent_name);
    let admission = db
        .put_plain_dispatch_if_issue_inactive(row, supersede)?
        .ok_or_else(|| duplicate_track_refusal(db, &issue_id, supersede))?;
    let id = admission.id;
    if let Err(error) = db.set_dispatch_status_checked(
        id,
        AgentDispatchStatus::Queued,
        AgentDispatchStatus::Spawning,
        None,
    ) {
        return match db.set_dispatch_status_checked(
            id,
            AgentDispatchStatus::Queued,
            AgentDispatchStatus::Failed,
            Some("tracked session reservation could not start"),
        ) {
            Ok(()) => Err(error.context("tracked issue was reserved but could not enter spawning")),
            Err(cleanup) => Err(error.context(format!(
                "tracked issue was reserved but could not enter spawning; reservation cleanup failed: {cleanup:#}"
            ))),
        };
    }
    Ok(admission)
}

/// Admit a reserved tracked launch against the shared lane budget (THE-4063).
/// A row that continues a lane which already ran is a next stage: it is always
/// admitted and draws nothing (`Ok(None)`). Any other row is a new lane; its
/// spawn is audited as a run whose id is returned, to finish with
/// [`finish_track_run`]. A refusal names the config key and closes the
/// reservation.
///
/// The reservation and the started run are both in the usage by the time it is
/// read, so two concurrent launches cannot both take the last slot (at worst
/// both are refused).
pub(crate) fn admit_track(
    db: &Db,
    budgets: Budgets,
    row_id: i64,
    now_ms: i64,
) -> Result<Option<i64>> {
    let error = match try_admit_track(db, budgets, row_id, now_ms) {
        Ok(admitted) => return Ok(admitted),
        Err(error) => error,
    };
    match fail_reservation(db, row_id, "refused by the lane budget") {
        Ok(()) => Err(error),
        Err(cleanup) => Err(error.context(format!(
            "tracked session reservation {row_id} could not be failed after the lane budget refused it: {cleanup:#}"
        ))),
    }
}

fn try_admit_track(db: &Db, budgets: Budgets, row_id: i64, now_ms: i64) -> Result<Option<i64>> {
    if db.dispatch_continues_lane(row_id)? {
        return Ok(None);
    }
    let key = format!("dispatch:{row_id}");
    let run = db.start_automation_run(&NewAutomationRun {
        rule_id: "operator:launch".into(),
        event_id: key.clone(),
        event_key: key,
        trigger_kind: "operator".into(),
        event_summary: "tracked launch".into(),
        action_cap: "sessions.open".into(),
        action_summary: "open a tracked agent session".into(),
        started_at: now_ms / 1000,
        autonomy: None,
    })?;
    let admitted = crate::automation_budget::admit_planned_at(
        db,
        &budgets.for_operator(),
        now_ms,
        SpawnKind::NewLane,
    );
    if let Err(refusal) = admitted {
        let reason = refusal.to_string();
        // A `skipped` run holds no spawn.
        db.finish_automation_run(run, "skipped", Some(&reason), None, now_ms / 1000)?;
        return Err(crate::public_refusal(format!(
            "{reason}; wait for a lane to finish or raise the limit"
        )));
    }
    Ok(Some(run))
}

/// Record how an admitted launch's open ended. Best effort: a failed open
/// still counts as a spawn, and so does a run left `started`.
pub(crate) fn finish_track_run(db: &Db, run: i64, error: Option<&anyhow::Error>) {
    let outcome = if error.is_some() {
        "failed"
    } else {
        "succeeded"
    };
    let detail = error.map(|error| format!("{error:#}"));
    if let Err(error) = db.finish_automation_run(
        run,
        outcome,
        None,
        detail.as_deref(),
        thegn_core::util::now(),
    ) {
        tracing::warn!(
            target: "thegn::automation",
            error = %format!("{error:#}"),
            "could not finish the tracked launch's run row"
        );
    }
}

/// Bind the daemon-issued session id to a reservation and publish it running.
/// If the second write fails, the session identity remains attached to the
/// active row so another attempt is still refused.
pub(crate) fn publish_reserved(db: &Db, row_id: i64, session_id: &str) -> Result<()> {
    match db.dispatch_run_ref(row_id)? {
        Some(run) if run.session_id == session_id => {}
        Some(run) if run.session_id.is_empty() => {
            // Compatibility for direct callers that have not gone through a
            // daemon OpenSpec. The normal tracked-open path binds in the
            // hosting daemon and records its epoch atomically.
            if !db.bind_dispatch_session(row_id, session_id)? {
                anyhow::bail!(
                    "tracked dispatch reservation {row_id} could not bind session {session_id}"
                );
            }
        }
        Some(_) => anyhow::bail!(
            "tracked dispatch reservation {row_id} was bound to a different session"
        ),
        None => anyhow::bail!("tracked dispatch reservation {row_id} disappeared"),
    }
    db.set_dispatch_status_checked(
        row_id,
        AgentDispatchStatus::Spawning,
        AgentDispatchStatus::Running,
        None,
    )
}

pub(crate) fn fail_reservation(db: &Db, row_id: i64, note: &str) -> Result<()> {
    db.set_dispatch_status_checked(
        row_id,
        AgentDispatchStatus::Spawning,
        AgentDispatchStatus::Failed,
        Some(note),
    )
}

pub(crate) fn qualify_track_account(
    issue_id: Option<String>,
    account: Option<String>,
) -> Option<String> {
    match (issue_id, account) {
        (Some(issue), Some(account)) => Some(format!("{issue}|account={account}")),
        (issue, None) => issue,
        (None, Some(_)) => None,
    }
}

#[cfg(test)]
fn insert_and_start_with_status(
    db: &Db,
    issue_id: &str,
    worktree_path: &str,
    agent_name: &str,
    session_id: &str,
    start: impl FnOnce(&Db, i64) -> Result<()>,
) -> Result<i64> {
    let (issue_id, worktree_path) =
        crate::cmd::dispatch::dispatch_identity(issue_id, worktree_path)?;
    insert_and_start_canonical(
        db,
        &issue_id,
        &worktree_path,
        agent_name,
        session_id,
        false,
        start,
    )
    .map(|admission| admission.id)
}

/// `insert_and_start` with `--supersede`: abandon any active row on the issue
/// (even a live one) in the admission transaction.
#[cfg(test)]
pub(crate) fn insert_and_start_superseding(
    db: &Db,
    issue_id: &str,
    worktree_path: &str,
    agent_name: &str,
    session_id: &str,
) -> Result<PlainAdmission> {
    let (issue_id, worktree_path) =
        crate::cmd::dispatch::dispatch_identity(issue_id, worktree_path)?;
    insert_and_start_canonical(
        db,
        &issue_id,
        &worktree_path,
        agent_name,
        session_id,
        true,
        start_plain_dispatch,
    )
}

/// Insert a plain row whose issue id and worktree path already came from
/// `crate::cmd::dispatch::dispatch_identity`, avoiding a second canonicalize
/// and Git toplevel probe.
fn insert_and_start_canonical(
    db: &Db,
    issue_id: &str,
    worktree_path: &str,
    agent_name: &str,
    session_id: &str,
    supersede: bool,
    start: impl FnOnce(&Db, i64) -> Result<()>,
) -> Result<PlainAdmission> {
    let admission = db
        .put_plain_dispatch_if_issue_inactive(
            track_row(issue_id, worktree_path, agent_name, session_id),
            supersede,
        )?
        .ok_or_else(|| duplicate_track_refusal(db, issue_id, supersede))?;
    let row_id = admission.id;
    // A headless agent can exit before this insert finishes. The daemon's
    // session-id exit lookup retries for only 500 ms, so that race may leave
    // the row unstamped; the failure cleanup below still makes it terminal.
    if let Err(error) = start(db, row_id) {
        let note = "plain session tracking could not start the inserted dispatch row";
        return match db.set_dispatch_status_checked(
            row_id,
            AgentDispatchStatus::Queued,
            AgentDispatchStatus::Failed,
            Some(note),
        ) {
            Ok(()) => Err(error.context(
                "dispatch row was written but could not be started; row marked failed",
            )),
            Err(cleanup_error) => Err(error.context(format!(
                "dispatch row was written but could not be started; marking it failed also failed: {cleanup_error:#}"
            ))),
        };
    }
    Ok(admission)
}

#[cfg(test)]
fn public_tracking_cleanup_refusal(
    refusal: &str,
    session_id: &str,
    kill: Result<&(), &anyhow::Error>,
) -> anyhow::Error {
    let message = match kill {
        Ok(()) => format!("{refusal}; newly opened session was killed during cleanup"),
        Err(_kill_error) => format!(
            "{refusal}; cleanup failed, session {session_id:?} may still be running untracked"
        ),
    };
    crate::public_refusal(message)
}

#[cfg(test)]
mod tests {
    use super::{
        IntegrationOutcome, insert_and_start, insert_and_start_with_status, qualify_track_account,
        track_integration, track_row,
    };
    use std::path::PathBuf;
    use tempfile::TempDir;
    use thegn_core::db::Db;
    use thegn_core::issue::AgentDispatchStatus;
    use thegn_core::store::NotificationStore;
    use thegn_core::util::git_ok;

    fn git_repo_named(name: &str) -> (TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("temporary git repo");
        let root = dir.path().join(name);
        std::fs::create_dir_all(&root).expect("create git repo root");
        assert!(git_ok(&root, &["init", "-q"]));
        assert!(git_ok(&root, &["config", "user.email", "t@t"]));
        assert!(git_ok(&root, &["config", "user.name", "t"]));
        assert!(git_ok(
            &root,
            &[
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-q",
                "-m",
                "init"
            ]
        ));
        (dir, root)
    }

    fn git_repo() -> (TempDir, PathBuf) {
        git_repo_named("tracked")
    }

    fn db(state: &crate::testenv::IsolatedState) -> Db {
        Db::open_at(&state.state_home().join("track.db")).expect("isolated database")
    }

    #[test]
    fn track_row_maps_plain_fields_and_binds_the_session() {
        let row = track_row("linear:THE-1976", "/worktree", "coder", "session-1");
        assert_eq!(row.issue_id, "linear:THE-1976");
        assert_eq!(row.worktree_path, "/worktree");
        assert_eq!(row.agent_name, "coder");
        assert_eq!(row.stage, None);
        assert_eq!(row.parent_id, None);
        assert_eq!(row.session_id, Some("session-1"));
        assert_eq!(row.artifact_path, None);
        assert_eq!(row.chunk_path, None);
    }

    #[test]
    fn account_qualified_tracking_separates_accounts_and_preserves_legacy_identity() {
        let a = qualify_track_account(Some("linear:THE-1".into()), Some("a".into()))
            .expect("account a identity");
        let same_a = qualify_track_account(Some("linear:THE-1".into()), Some("a".into()))
            .expect("same account identity");
        let b = qualify_track_account(Some("linear:THE-1".into()), Some("b".into()))
            .expect("account b identity");
        let legacy =
            qualify_track_account(Some("linear:THE-1".into()), None).expect("legacy identity");
        assert_eq!(a, same_a);
        assert_ne!(a, b);
        assert_eq!(legacy, "linear:THE-1");
    }

    #[test]
    fn account_qualified_duplicate_gate_only_blocks_the_same_account() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let path = worktree.to_str().expect("utf8 worktree");
        let account_a = qualify_track_account(Some("linear:THE-1".into()), Some("a".into()))
            .expect("account a");
        let account_b = qualify_track_account(Some("linear:THE-1".into()), Some("b".into()))
            .expect("account b");
        insert_and_start(&db, &account_a, path, "coder", "s1").expect("account a row");
        assert!(super::refuse_duplicate_track(&db, &account_a, path).is_err());
        super::refuse_duplicate_track(&db, &account_b, path)
            .expect("same key on a different account is distinct");
        assert!(super::refuse_duplicate_track(&db, "linear:THE-1", path).is_err());
    }

    #[test]
    fn duplicate_tracking_error_has_a_typed_active_dispatch_cause() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let path = worktree.to_str().expect("utf8 worktree");
        insert_and_start(&db, "linear:THE-3069", path, "coder", "session-a")
            .expect("first tracked run");

        let error = super::refuse_duplicate_track(&db, "linear:THE-3069", path)
            .expect_err("active tracked run is rejected");
        assert!(
            error
                .downcast_ref::<super::ActiveDispatchDuplicate>()
                .is_some()
        );
        assert!(format!("{error:#}").contains("already has an active dispatch row"));
    }

    #[test]
    fn insert_and_start_writes_a_plain_running_row_visible_to_roster_list() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let row_id = insert_and_start(
            &db,
            "LINEAR:THE-1976",
            worktree.to_str().expect("utf8 worktree"),
            "coder",
            "session-1976",
        )
        .expect("tracked row");
        let row = db
            .get_dispatch(row_id)
            .expect("read row")
            .expect("row exists");
        assert_eq!(row.issue_id, "linear:THE-1976");
        assert_eq!(
            row.worktree_path,
            std::fs::canonicalize(&worktree)
                .expect("canonical worktree")
                .to_string_lossy()
        );
        assert_eq!(row.status, AgentDispatchStatus::Running);
        assert_eq!(row.stage, None);
        assert_eq!(row.session_id.as_deref(), Some("session-1976"));
        assert_eq!(
            db.dispatch_kind(row_id).expect("row kind").as_deref(),
            Some("plain")
        );
        let (listed, truncated) = db
            .dispatch_history_page(None, 50)
            .expect("dispatch list roster query");
        assert!(!truncated);
        assert!(listed.iter().any(|listed| listed.id == row_id));
    }

    #[test]
    fn concurrent_plain_tracking_admits_only_one_active_issue() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db_path = state.state_home().join("track.db");
        let _initialized = Db::open_at(&db_path).expect("initialize shared dispatch database");
        let issue = "linear:THE-2532".to_string();
        let worktree = worktree.to_string_lossy().into_owned();
        let gate = std::sync::Arc::new(std::sync::Barrier::new(2));
        let workers = (0..2)
            .map(|_| {
                let gate = gate.clone();
                let db_path = db_path.clone();
                let issue = issue.clone();
                let worktree = worktree.clone();
                std::thread::spawn(move || {
                    let db = Db::open_at(&db_path).expect("open shared dispatch database");
                    gate.wait();
                    super::reserve_track(&db, &issue, &worktree, "coder", false)
                })
            })
            .collect::<Vec<_>>();
        let outcomes = workers
            .into_iter()
            .map(|worker| worker.join().expect("tracking worker"))
            .collect::<Vec<_>>();

        assert_eq!(outcomes.iter().filter(|outcome| outcome.is_ok()).count(), 1);
        assert_eq!(
            outcomes.iter().filter(|outcome| outcome.is_err()).count(),
            1
        );
        let db = Db::open_at(&db_path).expect("read shared dispatch database");
        let rows = db.list_dispatches().expect("list reservations");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, AgentDispatchStatus::Spawning);
        assert_eq!(rows[0].session_id, None);
    }

    #[test]
    fn tracked_launches_share_the_lane_budget_and_later_stages_are_free() {
        use thegn_core::automation_budget::Budgets;
        use thegn_core::store::AutomationStore;
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let path = worktree.to_str().expect("utf8 worktree");
        let now_ms = thegn_core::util::now_ms();
        let budgets = |lanes, spawns| Budgets {
            max_concurrent_lanes: lanes,
            max_spawns_per_day: spawns,
        };
        let reserve = |issue: &str| {
            super::reserve_track(&db, issue, path, "coder", false)
                .expect("reserve")
                .id
        };
        let status = |row: i64| {
            db.get_dispatch(row)
                .expect("read row")
                .expect("row exists")
                .status
        };

        let coder = reserve("linear:THE-1");
        let run = super::admit_track(&db, budgets(1, 1), coder, now_ms)
            .expect("the first lane fits")
            .expect("a new lane is audited");
        super::finish_track_run(&db, run, None);
        super::publish_reserved(&db, coder, "session-1").expect("publish");
        let usage = db.automation_budget_usage(now_ms).expect("usage");
        assert_eq!((usage.active_lanes, usage.spawns_24h), (1, 1));

        // A second lane is refused, names the key, and holds nothing.
        let refused = reserve("linear:THE-2");
        let error = super::admit_track(&db, budgets(1, 9), refused, now_ms)
            .expect_err("the lane cap is shared");
        assert!(
            format!("{error:#}").contains("[automations] max_concurrent_lanes"),
            "{error:#}"
        );
        assert_eq!(status(refused), AgentDispatchStatus::Failed);
        let usage = db.automation_budget_usage(now_ms).expect("usage");
        assert_eq!((usage.active_lanes, usage.spawns_24h), (1, 1));

        // The first lane's review is a next stage: no spawn, never refused.
        db.update_dispatch_status(coder, AgentDispatchStatus::Done)
            .expect("finish the coder");
        let review = reserve("linear:THE-1");
        assert_eq!(
            super::admit_track(&db, budgets(1, 1), review, now_ms).expect("next stage"),
            None
        );
        let usage = db.automation_budget_usage(now_ms).expect("usage");
        assert_eq!(usage.spawns_24h, 1);

        // `0` switches automation off, not the operator.
        let own = reserve("linear:THE-3");
        assert!(
            super::admit_track(&db, budgets(0, 0), own, now_ms)
                .expect("the operator still launches")
                .is_some()
        );
    }

    #[test]
    fn reserved_dispatch_retains_the_published_session_identity() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let row = super::reserve_track(
            &db,
            "linear:THE-2532",
            worktree.to_str().expect("utf8 worktree"),
            "coder",
            false,
        )
        .expect("reserve issue before launch")
        .id;

        super::publish_reserved(&db, row, "session-2532").expect("publish session id");

        let run = db
            .dispatch_run_ref(row)
            .expect("read dispatch run")
            .expect("run exists");
        assert_eq!(run.session_id, "session-2532");
        assert_eq!(
            db.get_dispatch(row)
                .expect("read row")
                .expect("row exists")
                .status,
            AgentDispatchStatus::Running
        );
    }

    #[test]
    fn insert_and_start_refuses_an_invalid_issue_id() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let error = insert_and_start(
            &db,
            "linear:THE 1976",
            worktree.to_str().expect("utf8 worktree"),
            "coder",
            "session-invalid",
        )
        .expect_err("invalid issue id must be refused");
        assert!(format!("{error:#}").contains("invalid pipeline issue id"));
        assert!(db.list_dispatches().expect("roster list").is_empty());
    }

    #[test]
    fn insert_and_start_refuses_a_duplicate_active_issue() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let worktree = worktree.to_str().expect("utf8 worktree");
        insert_and_start(&db, "linear:THE-1976", worktree, "coder", "session-1")
            .expect("first tracked row");
        let error = insert_and_start(&db, "LINEAR:THE-1976", worktree, "coder", "session-2")
            .expect_err("duplicate active issue must be refused");
        assert!(format!("{error:#}").contains("already has an active dispatch row"));
        let (active, truncated) = db
            .list_dispatches_with_status(
                &[
                    AgentDispatchStatus::Queued,
                    AgentDispatchStatus::Spawning,
                    AgentDispatchStatus::Running,
                    AgentDispatchStatus::WaitingHuman,
                    AgentDispatchStatus::PrOpen,
                ],
                50,
            )
            .expect("active roster list");
        assert!(!truncated);
        assert_eq!(active.len(), 1);
    }

    #[test]
    fn insert_and_start_marks_a_row_failed_when_starting_fails() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let error = insert_and_start_with_status(
            &db,
            "linear:THE-1976",
            worktree.to_str().expect("utf8 worktree"),
            "coder",
            "session-failed-start",
            |_db, _row_id| Err(anyhow::anyhow!("forced start failure")),
        )
        .expect_err("forced start failure");
        assert!(format!("{error:#}").contains("forced start failure"));
        let rows = db.list_dispatches().expect("roster list");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, AgentDispatchStatus::Failed);
        assert_eq!(
            db.dispatch_notes(rows[0].id, None, 0)
                .expect("failure note")
                .last()
                .expect("failure note exists")
                .text,
            "plain session tracking could not start the inserted dispatch row"
        );
        let (active, _) = db
            .list_dispatches_with_status(
                &[
                    AgentDispatchStatus::Queued,
                    AgentDispatchStatus::Spawning,
                    AgentDispatchStatus::Running,
                    AgentDispatchStatus::WaitingHuman,
                    AgentDispatchStatus::PrOpen,
                ],
                50,
            )
            .expect("active roster list");
        assert!(active.is_empty());
    }

    #[test]
    fn track_integration_moves_running_to_landed() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let path = worktree.to_str().expect("utf8 worktree");
        track_integration(&db, path, "tracked", "land", IntegrationOutcome::Landed)
            .expect("land row");
        let rows = db.list_dispatches().expect("roster list");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].issue_id, "local:tracked");
        assert_eq!(rows[0].status, AgentDispatchStatus::Landed);
        assert_eq!(rows[0].agent_name, "land");
    }

    #[test]
    fn track_integration_canonicalizes_the_worktree_once() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let path = worktree.to_str().expect("utf8 worktree");
        let before = thegn_core::util::core_git_spawn_count();
        track_integration(&db, path, "tracked", "land", IntegrationOutcome::Landed)
            .expect("land row");
        assert_eq!(thegn_core::util::core_git_spawn_count() - before, 1);
    }

    #[test]
    fn duplicate_track_gate_ignores_dispatch_report_bodies() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let path = worktree.to_str().expect("utf8 worktree");
        let row_id = insert_and_start(&db, "linear:THE-3069", path, "coder", "session-a")
            .expect("first tracked run");
        let raw = rusqlite::Connection::open(state.state_home().join("track.db"))
            .expect("raw database connection");
        raw.execute(
            "UPDATE agent_dispatches SET report = X'ff' WHERE id = ?1",
            rusqlite::params![row_id],
        )
        .expect("corrupt report body");

        let error = super::refuse_duplicate_track(&db, "linear:THE-3069", path)
            .expect_err("active tracked run is rejected");
        assert!(
            error
                .downcast_ref::<super::ActiveDispatchDuplicate>()
                .is_some(),
            "the duplicate gate must not decode report bodies: {error:#}"
        );
    }

    #[test]
    fn track_integration_moves_running_to_failed_for_a_refused_gate() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        track_integration(
            &db,
            worktree.to_str().expect("utf8 worktree"),
            "tracked",
            "land",
            IntegrationOutcome::RefusedGate,
        )
        .expect("failed land row");
        let rows = db.list_dispatches().expect("roster list");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, AgentDispatchStatus::Failed);
    }

    #[test]
    fn track_integration_is_idempotent_for_a_repeat_land() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let path = worktree.to_str().expect("utf8 worktree");
        track_integration(&db, path, "tracked", "land", IntegrationOutcome::Landed)
            .expect("first land row");
        track_integration(&db, path, "tracked", "land", IntegrationOutcome::Landed)
            .expect("repeat land row");
        assert_eq!(db.list_dispatches().expect("roster list").len(), 1);
    }

    #[test]
    fn track_integration_does_not_change_a_foreign_active_row() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let path = worktree.to_str().expect("utf8 worktree");
        insert_and_start(&db, "linear:THE-1980", path, "coder", "session-1980")
            .expect("active row");
        track_integration(
            &db,
            path,
            "tracked",
            "land",
            IntegrationOutcome::RefusedGate,
        )
        .expect("ignored foreign row");
        let rows = db.list_dispatches().expect("roster list");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, AgentDispatchStatus::Running);
        assert_eq!(rows[0].agent_name, "coder");
    }

    #[test]
    fn track_integration_records_a_new_outcome_after_a_different_terminal_one() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let path = worktree.to_str().expect("utf8 worktree");
        track_integration(
            &db,
            path,
            "tracked",
            "land",
            IntegrationOutcome::RefusedGate,
        )
        .expect("refused land row");
        track_integration(&db, path, "tracked", "land", IntegrationOutcome::Landed)
            .expect("successful land row");
        let rows = db.list_dispatches().expect("roster list");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].status, AgentDispatchStatus::Landed);
        assert_eq!(rows[1].status, AgentDispatchStatus::Failed);
    }

    #[test]
    fn track_integration_records_an_integrate_row_as_landed() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        track_integration(
            &db,
            worktree.to_str().expect("utf8 worktree"),
            "tracked",
            "integrate",
            IntegrationOutcome::Landed,
        )
        .expect("integrate row");
        let rows = db.list_dispatches().expect("roster list");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, AgentDispatchStatus::Landed);
        assert_eq!(rows[0].agent_name, "integrate");
        assert!(
            rows[0]
                .session_id
                .as_deref()
                .is_some_and(|session| session.starts_with("integrate-"))
        );
    }

    #[test]
    fn track_integration_is_idempotent_for_a_repeat_integrate() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let path = worktree.to_str().expect("utf8 worktree");
        track_integration(
            &db,
            path,
            "tracked",
            "integrate",
            IntegrationOutcome::Landed,
        )
        .expect("first integrate row");
        track_integration(
            &db,
            path,
            "tracked",
            "integrate",
            IntegrationOutcome::Landed,
        )
        .expect("repeat integrate row");
        assert_eq!(db.list_dispatches().expect("roster list").len(), 1);
    }

    #[test]
    fn track_integration_integrate_does_not_change_a_foreign_active_row() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let path = worktree.to_str().expect("utf8 worktree");
        insert_and_start(&db, "linear:THE-1980", path, "coder", "session-1980")
            .expect("active row");
        track_integration(
            &db,
            path,
            "tracked",
            "integrate",
            IntegrationOutcome::RefusedGate,
        )
        .expect("ignored foreign row");
        let rows = db.list_dispatches().expect("roster list");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, AgentDispatchStatus::Running);
        assert_eq!(rows[0].agent_name, "coder");
    }

    #[test]
    fn track_integration_records_an_integrate_gate_refusal_as_failed() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        track_integration(
            &db,
            worktree.to_str().expect("utf8 worktree"),
            "tracked",
            "integrate",
            IntegrationOutcome::RefusedGate,
        )
        .expect("failed integrate row");
        let rows = db.list_dispatches().expect("roster list");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, AgentDispatchStatus::Failed);
        assert_eq!(rows[0].agent_name, "integrate");
    }

    #[test]
    fn refuse_active_issue_fails_closed_when_the_active_roster_is_truncated() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let path = worktree.to_str().expect("utf8 worktree");
        insert_and_start(&db, "linear:CAP-1", path, "coder", "s1").expect("row 1");
        insert_and_start(&db, "linear:CAP-2", path, "coder", "s2").expect("row 2");
        let error = super::refuse_active_issue(&db, "linear:CAP-3", 1, false)
            .expect_err("truncated active roster must refuse");
        assert!(format!("{error:#}").contains("more than 1 active dispatch rows"));
        super::refuse_active_issue(&db, "linear:CAP-3", 2, false).expect("complete roster, no dup");
    }

    #[test]
    fn refuse_duplicate_track_refuses_an_active_issue_before_the_open() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let path = worktree.to_str().expect("utf8 worktree");
        let row_id = insert_and_start(&db, "linear:THE-1976", path, "coder", "session-1")
            .expect("first tracked row");
        let error = super::refuse_duplicate_track(&db, "LINEAR:THE-1976", path)
            .expect_err("a duplicate tracked open must be refused before launch");
        assert!(format!("{error:#}").contains("already has an active dispatch row"));
        // THE-3310: the refusal must survive main's public-text filter instead
        // of collapsing to the generic "could not complete" line.
        let shown = crate::user_error_message(&error);
        assert!(
            shown.contains("issue linear:THE-1976 already has an active dispatch row"),
            "{shown}"
        );
        assert!(shown.contains("--supersede"), "{shown}");
        assert!(
            shown.contains(&format!("thegn dispatch set-status {row_id} abandoned")),
            "{shown}"
        );
        assert!(shown.contains(&format!("row {row_id}")), "{shown}");
    }

    #[test]
    fn nonzero_exit_then_rerun_succeeds_and_supersedes() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let path = worktree.to_str().expect("utf8 worktree");
        let old = insert_and_start(&db, "linear:THE-4048", path, "coder", "session-1")
            .expect("first tracked row");
        db.stamp_dispatch_exit(
            &db.dispatch_run_ref(old)
                .expect("read run")
                .expect("run exists"),
            Some(1),
        )
        .expect("stamp exit");
        db.set_dispatch_status_checked(
            old,
            AgentDispatchStatus::Running,
            AgentDispatchStatus::WaitingHuman,
            Some("worker exited 1"),
        )
        .expect("park row");
        super::refuse_duplicate_track(&db, "linear:THE-4048", path)
            .expect("an exited parked row must not block");
        // No `--supersede`: the exited parked row alone must not block.
        let new = insert_and_start(&db, "linear:THE-4048", path, "coder", "session-2")
            .expect("rerun admitted without --supersede");
        assert_ne!(new, old);
        let old_row = db.get_dispatch(old).expect("read").expect("exists");
        assert_eq!(old_row.status, AgentDispatchStatus::Abandoned);
    }

    #[test]
    fn supersede_against_a_lead_bound_row_names_the_lease() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let path = worktree.to_str().expect("utf8 worktree");
        db.acquire_pipeline_lease("lease-9", "lead-a", 300)
            .expect("lease query")
            .expect("lease acquired");
        let old = db
            .put_dispatch_with_parent_check_led(
                thegn_core::issue::NewDispatch::new("linear:THE-4050", path, "coder"),
                thegn_core::db::LeadProof::Lease {
                    name: "lease-9",
                    owner: "lead-a",
                },
            )
            .expect("lease-bound row");
        let error = super::insert_and_start_superseding(
            &db,
            "linear:THE-4050",
            path,
            "coder",
            "session-2",
        )
        .expect_err("a lease-bound row cannot be superseded");
        assert!(
            error
                .downcast_ref::<super::ActiveDispatchDuplicate>()
                .is_some(),
            "{error:#}"
        );
        let shown = crate::user_error_message(&error);
        assert!(shown.contains("lease-9"), "{shown}");
        assert!(shown.contains(&format!("row {old}")), "{shown}");
        assert_eq!(
            db.get_dispatch(old).expect("read").expect("exists").status,
            AgentDispatchStatus::Queued
        );
    }

    #[test]
    fn supersede_flag_abandons_a_live_row_and_starts_the_new_one() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let path = worktree.to_str().expect("utf8 worktree");
        let old = insert_and_start(&db, "linear:THE-4049", path, "coder", "session-1")
            .expect("live row");
        insert_and_start(&db, "linear:THE-4049", path, "coder", "session-2")
            .expect_err("a live row blocks without --supersede");
        let admission = super::insert_and_start_superseding(
            &db,
            "linear:THE-4049",
            path,
            "coder",
            "session-2",
        )
        .expect("supersede admitted");
        assert_eq!(admission.superseded, vec![old]);
        assert_eq!(
            db.get_dispatch(admission.id)
                .expect("read")
                .expect("exists")
                .status,
            AgentDispatchStatus::Running
        );
        assert_eq!(
            db.get_dispatch(old).expect("read").expect("exists").status,
            AgentDispatchStatus::Abandoned
        );
    }

    #[test]
    fn duplicate_track_refusal_names_manual_recovery_for_a_non_daemon_park() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let path = worktree.to_str().expect("utf8 worktree");
        let row_id = insert_and_start(&db, "linear:THE-3688", path, "coder", "session-1")
            .expect("tracked row");
        db.update_dispatch_status_with_note(
            row_id,
            AgentDispatchStatus::WaitingHuman,
            "unknown worker exit category; final screen is untrusted; human review required",
        )
        .expect("park row outside automatic reap policy");

        let error = super::refuse_duplicate_track(&db, "LINEAR:THE-3688", path)
            .expect_err("non-daemon parks still block a duplicate");
        let shown = crate::user_error_message(&error);
        assert!(shown.contains("thegn dispatch set-status"), "{shown}");
        assert!(
            shown.contains(&format!("set-status {row_id} abandoned")),
            "{shown}"
        );
    }

    #[test]
    fn refuse_duplicate_track_admits_an_issue_whose_row_is_terminal() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let path = worktree.to_str().expect("utf8 worktree");
        let row = insert_and_start(&db, "linear:THE-1976", path, "coder", "session-1")
            .expect("first tracked row");
        db.set_dispatch_status_checked(
            row,
            AgentDispatchStatus::Running,
            AgentDispatchStatus::Done,
            Some("supervisor accepted the artifact"),
        )
        .expect("close the row");
        super::refuse_duplicate_track(&db, "LINEAR:THE-1976", path)
            .expect("a terminal row no longer blocks a tracked open");
    }

    #[cfg(unix)]
    #[test]
    fn track_integration_records_a_worktree_whose_basename_has_whitespace() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo_named("fix login");
        let db = db(&state);
        let path = worktree.to_str().expect("utf8 worktree");
        let label = worktree
            .file_name()
            .expect("worktree basename")
            .to_str()
            .expect("utf8 basename");
        track_integration(&db, path, label, "land", IntegrationOutcome::Landed)
            .expect("a whitespace basename must still be trackable");
        let rows = db.list_dispatches().expect("roster list");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].issue_id, "local:fix-login");
        assert_eq!(rows[0].status, AgentDispatchStatus::Landed);
        assert_eq!(super::integration_issue_id("a\tb\nc"), "local:a-b-c");

        let (_colon_repo_dir, colon_worktree) = git_repo_named("fix login:");
        let colon_path = colon_worktree.to_str().expect("utf8 worktree");
        let colon_label = colon_worktree
            .file_name()
            .expect("worktree basename")
            .to_str()
            .expect("utf8 basename");
        track_integration(
            &db,
            colon_path,
            colon_label,
            "land",
            IntegrationOutcome::RefusedGate,
        )
        .expect("a whitespace basename ending in a colon must still be trackable");
        let rows = db.list_dispatches().expect("roster list");
        assert_eq!(rows.len(), 2);
        let colon_row = rows
            .iter()
            .find(|row| row.issue_id == "local:fix-login-")
            .expect("the colon basename gets its own issue id");
        assert_eq!(colon_row.status, AgentDispatchStatus::Failed);
    }

    #[test]
    fn public_duplicate_refusal_preserves_both_cleanup_outcomes_without_diagnostics() {
        let refusal = "issue linear:THE-1 already has an active dispatch row 7";
        let killed = crate::user_error_message(&super::public_tracking_cleanup_refusal(
            refusal,
            "session-1",
            Ok(&()),
        ));
        assert!(killed.contains("session was killed"), "{killed}");

        let kill_error = anyhow::anyhow!("private kill diagnostic");
        let failed = crate::user_error_message(&super::public_tracking_cleanup_refusal(
            refusal,
            "session-1",
            Err(&kill_error),
        ));
        assert!(failed.contains("cleanup failed"), "{failed}");
        assert!(failed.contains("session-1"), "{failed}");
        assert!(failed.contains("untracked"), "{failed}");
        assert!(!failed.contains("private kill diagnostic"), "{failed}");
    }

    #[test]
    fn track_integration_advances_an_active_blank_stage_plain_row() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let path = worktree.to_str().expect("utf8 worktree");
        let (_, canonical) =
            crate::cmd::dispatch::dispatch_identity("local:tracked", path).expect("identity");
        let mut new = thegn_core::issue::NewDispatch::new("linear:BLANK-1", &canonical, "land");
        new.stage = Some("   ");
        let row_id = db
            .put_dispatch_with_parent_check(new)
            .expect("blank-stage plain row");
        assert_eq!(
            db.dispatch_kind(row_id).expect("row kind").as_deref(),
            Some("plain")
        );
        track_integration(&db, path, "tracked", "land", IntegrationOutcome::Landed)
            .expect("advance active blank-stage plain row");
        let rows = db.list_dispatches().expect("roster list");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, row_id);
        assert_eq!(rows[0].status, AgentDispatchStatus::Landed);
    }

    #[test]
    fn track_integration_is_a_no_op_beside_an_active_staged_row() {
        let state = crate::testenv::IsolatedState::new();
        let (_repo_dir, worktree) = git_repo();
        let db = db(&state);
        let path = worktree.to_str().expect("utf8 worktree");
        let (_, canonical) =
            crate::cmd::dispatch::dispatch_identity("local:tracked", path).expect("identity");
        let mut new = thegn_core::issue::NewDispatch::new("linear:STG-1", &canonical, "land");
        new.stage = Some("code");
        db.put_dispatch_with_parent_check(new).expect("staged row");
        track_integration(&db, path, "tracked", "land", IntegrationOutcome::Landed)
            .expect("no-op beside staged active row");
        let rows = db.list_dispatches().expect("roster list");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, AgentDispatchStatus::Queued);
    }
}
