//! `thegn session move` — migrate one persisted session presentation between
//! profile databases. The operation is intentionally host-local: it never
//! reroots the process, loads target configuration, or becomes a daemon API.

use anyhow::{Context, Result, anyhow, bail};
use futures::future::BoxFuture;
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::outln;
use thegn_core::profile::{self, ProfilePaths};
use thegn_core::session_migration::{
    HistoryPolicy, MigrationBundle, MigrationCounts, plan_migration,
};
use thegn_core::store::{ControlStore, DaemonRow, SessionMigrationStore};
use thegn_svc::control::SessionInfo;
use thegn_svc::control::client::ControlClient;

use super::session::SessionAction;
use super::session_move_prefs::{self as prefs_leg, PrefsAudit, PrefsLeg};
use crate::client_prefs::FileStore;

const OPAQUE_PAYLOAD_WARNING: &str = "opaque pane commands, scrollback, dispatch reports, and notes are carried unchanged and are not included in this audit";
const HISTORY_DROPPED_NOTICE: &str = "content history is dropped by default (pass --include-history to include it); history contents are not included in this audit";
const KILL_CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);
const KILL_CONFIRM_POLL: Duration = Duration::from_millis(25);

trait MigrationControl {
    fn health(&self) -> BoxFuture<'_, Result<()>>;
    fn verify_scope(&self, scopes: &[String]) -> BoxFuture<'_, Result<()>>;
    fn sessions(&self) -> BoxFuture<'_, Result<Vec<SessionInfo>>>;
    fn kill(&self, session: &str) -> BoxFuture<'_, Result<()>>;
    fn notify_push(&self, note: &thegn_svc::control::PushedNote) -> BoxFuture<'_, Result<i64>>;
}

impl MigrationControl for ControlClient {
    fn health(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move { ControlClient::health(self).await })
    }

    fn verify_scope(&self, scopes: &[String]) -> BoxFuture<'_, Result<()>> {
        let scopes = scopes.to_vec();
        Box::pin(async move { crate::daemon::client::verify_daemon_scope(self, &scopes).await })
    }

    fn sessions(&self) -> BoxFuture<'_, Result<Vec<SessionInfo>>> {
        Box::pin(async move { ControlClient::sessions(self).await })
    }

    fn kill(&self, session: &str) -> BoxFuture<'_, Result<()>> {
        let session = session.to_string();
        Box::pin(async move { ControlClient::kill(self, &session).await })
    }

    fn notify_push(&self, note: &thegn_svc::control::PushedNote) -> BoxFuture<'_, Result<i64>> {
        let note = note.clone();
        Box::pin(async move { ControlClient::notify_push(self, &note).await })
    }
}

/// The stable, payload-free audit emitted by a move. Opaque content history
/// and credentials are deliberately absent.
#[derive(Debug, Serialize)]
struct MigrationAudit {
    source_profile: String,
    target_profile: String,
    worktree: String,
    groups: Vec<String>,
    counts: MigrationCounts,
    live_ids: Vec<String>,
    killed_ids: Vec<String>,
    target_dispatch_ids: Vec<i64>,
    dry_run: bool,
    target_committed: bool,
    target_confirmed: bool,
    source_deleted: bool,
    resumed: bool,
    include_history: bool,
    opaque_payload_warning: String,
    notification: NotificationAudit,
    /// Sidebar pins and collapse marks, which live in the client preferences
    /// rather than the database.
    client_prefs: PrefsAudit,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Serialize)]
struct NotificationAudit {
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    warning: Option<String>,
}

impl MigrationAudit {
    fn new(source: &str, target: &str, worktree: &str, dry_run: bool) -> Self {
        Self {
            source_profile: source.to_string(),
            target_profile: target.to_string(),
            worktree: worktree.to_string(),
            groups: Vec::new(),
            counts: MigrationCounts::default(),
            live_ids: Vec::new(),
            killed_ids: Vec::new(),
            target_dispatch_ids: Vec::new(),
            dry_run,
            target_committed: false,
            target_confirmed: false,
            source_deleted: false,
            resumed: false,
            include_history: false,
            opaque_payload_warning: HISTORY_DROPPED_NOTICE.to_string(),
            notification: NotificationAudit {
                status: "not_attempted".to_string(),
                warning: None,
            },
            client_prefs: PrefsAudit::nothing(),
            error: None,
        }
    }
}

/// Entry point called before the ordinary session daemon connection is made.
pub async fn run(_cfg: &Config, action: SessionAction) -> Result<()> {
    let SessionAction::Move {
        worktree,
        to_profile,
        kill,
        dry_run,
        json,
        include_history,
    } = action
    else {
        unreachable!("session_move::run called for a non-move action")
    };

    let source = profile::active();
    let target = profile::resolve_active_target(&to_profile)?;
    let mut audit = MigrationAudit::new(&source.name, &target.name, &worktree, dry_run);
    audit.include_history = include_history;
    if include_history {
        audit.opaque_payload_warning = OPAQUE_PAYLOAD_WARNING.to_string();
    }

    let target_db_path = profile_db_path(&target, &profile::default_state_home());
    // A real move holds both source-owner fences and the daemon's per-worktree
    // open fence until after target commit, source cleanup and notification.
    // Dry-run preserves its strict no-write contract and therefore only probes
    // the existing singleton; it never deletes source state.
    let _source_guard = source_migration_guard(&source, &worktree, dry_run)?;
    let source_db = if dry_run {
        dry_run_open_at(
            &thegn_core::util::xdg_state_home().join("thegn/thegn.db"),
            "source",
        )?
        .ok_or_else(|| anyhow!("source profile database does not exist"))?
    } else {
        Db::open().context("open source profile database")?
    };
    let session = thegn_core::db::session();
    let mut bundle =
        source_db.migration_snapshot(&source.name, &target.name, &session, &worktree)?;
    // Each profile's client preferences, read without writing. A profile whose
    // document already imported the legacy sidebar rows keeps its pins and
    // collapse marks there, so the database copies are dead: neither carried
    // nor allowed to conflict.
    let source_side = prefs_leg::Side::read(FileStore::in_dir(
        thegn_core::util::xdg_state_home().join("thegn"),
    ));
    let target_side = prefs_leg::Side::read(FileStore::in_dir(
        target_db_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default(),
    ));
    if source_side.sidebar_migrated() {
        bundle.ui_state.clear();
        bundle.ui_state_in_prefs = true;
    }
    let history = if include_history {
        HistoryPolicy::Include
    } else {
        HistoryPolicy::Drop
    };
    fill_bundle_audit(&mut audit, &bundle, history);
    if let Err(error) = thegn_core::session_migration::check_bundle_bounds(&bundle) {
        return fail(
            &mut audit,
            json,
            &format!("refusing to move: {error}"),
            false,
        );
    }
    if bundle.worktree.is_none() && bundle.groups.is_empty() && bundle.dispatches.is_empty() {
        return fail(
            &mut audit,
            json,
            "worktree path is not registered and has no session groups or dispatches",
            false,
        );
    }

    let target_db = if dry_run {
        dry_run_open_at(&target_db_path, "target")?
    } else {
        Db::open_read_only_wal_at(&target_db_path).with_context(|| {
            format!(
                "open target profile database for preflight at {}",
                target_db_path.display()
            )
        })?
    };

    let mut target_state = target_db
        .as_ref()
        .map(|db| db.migration_target_snapshot(&session, &worktree))
        .transpose()?
        .unwrap_or_default();
    if target_side.sidebar_migrated() {
        target_state.ui_state.clear();
    }
    let group_names: Vec<String> = bundle
        .groups
        .iter()
        .map(|group| group.name.clone())
        .collect();
    let plan = match plan_migration(bundle, target_state, history) {
        Ok(plan) => plan,
        Err(conflict) => return fail(&mut audit, json, &conflict.to_string(), false),
    };
    let refs = match referenced_session_ids(&plan.bundle) {
        Ok(refs) => refs,
        Err(error) => {
            return fail(
                &mut audit,
                json,
                &format!("refusing to move: {error}"),
                false,
            );
        }
    };
    audit.resumed = plan.resumed;

    let selection = source_side.selection(&group_names).unwrap_or_default();
    let leg_plan = prefs_leg::plan(
        &selection,
        &source_side,
        &target_side,
        profile::instance_running_at(&target),
    );
    let prefs_move = PrefsLeg::new(leg_plan, selection, source_side, target_side);
    audit.client_prefs = prefs_move.audit();

    let (source_client, listed) = source_daemon(&source_db, &refs).await?;
    let live_ids = live_session_ids(&listed, &refs, &worktree);
    audit.live_ids = live_ids.iter().cloned().collect();

    if dry_run {
        if !audit.live_ids.is_empty() && !kill {
            audit.notification.warning = Some(
                "live source sessions require --kill for a real move; dry-run did not kill them"
                    .to_string(),
            );
        } else if !audit.live_ids.is_empty() {
            audit.notification.warning = Some(
                "--kill would terminate these live source sessions; dry-run did not kill them"
                    .to_string(),
            );
        }
        return report(&audit, json);
    }

    if let Some(message) = live_move_refusal(&live_ids, kill) {
        return fail(&mut audit, json, message, false);
    }
    if !live_ids.is_empty() {
        let Some(client) = source_client.as_deref() else {
            return fail(
                &mut audit,
                json,
                "live source sessions found but the source daemon is unavailable",
                false,
            );
        };
        if let Err(error) = kill_and_relist(client, &live_ids, &refs, &worktree, &mut audit).await {
            return fail(&mut audit, json, &error.to_string(), false);
        }
    }

    // No writable target handle exists until every conflict/liveness check and
    // requested kill has completed. In particular, a refused live move cannot
    // create or migrate the target database.
    drop(target_db);
    let target_db = Db::open_at(&target_db_path).with_context(|| {
        format!(
            "open target profile database at {}",
            target_db_path.display()
        )
    })?;
    if let Err(error) =
        commit_target_then_cleanup(&source_db, &target_db, &plan, &mut audit, &mut |audit| {
            prefs_move.carry(&mut audit.client_prefs)
        })
    {
        let retryable = audit.target_committed;
        return fail(&mut audit, json, &format!("{error:#}"), retryable);
    }
    prefs_move.release(&mut audit.client_prefs);

    audit.notification = notify_target(
        &target_db_path,
        &target_db,
        &source.name,
        &target.name,
        &worktree,
    )
    .await;
    report(&audit, json)
}

/// Establish the source fences before opening either migration database.
fn source_migration_guard(
    source: &ProfilePaths,
    worktree: &str,
    dry_run: bool,
) -> Result<Option<profile::SessionMigrationGuard>> {
    if dry_run {
        if profile::instance_running_at(source) {
            bail!("the source profile has another interactive instance running");
        }
        return Ok(None);
    }
    profile::acquire_session_migration(source, worktree).map(Some)
}

fn fill_bundle_audit(audit: &mut MigrationAudit, bundle: &MigrationBundle, history: HistoryPolicy) {
    // `imported_bundle(bundle, history)` copies the whole bundle (including
    // scrollback) only to clear `notes` under Drop; count the kept note rows
    // directly so the preflight audit never copies opaque payloads.
    let dispatch_notes = match history {
        HistoryPolicy::Include => bundle.notes.len(),
        HistoryPolicy::Drop => 0,
    };
    audit.groups = bundle
        .groups
        .iter()
        .map(|group| group.name.clone())
        .collect();
    audit.counts = MigrationCounts {
        worktrees: usize::from(bundle.worktree.is_some()),
        tab_groups: bundle.groups.len(),
        group_tabs: bundle.groups.iter().map(|group| group.tabs.len()).sum(),
        ui_state: bundle.ui_state.len(),
        dispatches: bundle.dispatches.len(),
        dispatch_notes,
        attention: 0,
    };
}

/// Target import, read-back confirmation, then `carry_prefs` (the client
/// preferences leg), and only then the source cleanup: every step that can
/// fail and be retried runs while the source is still intact.
fn commit_target_then_cleanup(
    source_db: &dyn SessionMigrationStore,
    target_db: &dyn SessionMigrationStore,
    plan: &thegn_core::session_migration::MigrationPlan,
    audit: &mut MigrationAudit,
    carry_prefs: &mut dyn FnMut(&mut MigrationAudit) -> Result<()>,
) -> Result<()> {
    let imported = target_db
        .import_migration(plan)
        .map_err(|error| anyhow!("target profile import failed before commit: {error}"))?;
    audit.target_committed = true;
    audit.target_dispatch_ids = if imported.dispatch_id_map.is_empty() {
        plan.target
            .dispatches
            .iter()
            .map(|dispatch| dispatch.source_id)
            .collect()
    } else {
        imported.dispatch_id_map.values().copied().collect()
    };
    audit.target_dispatch_ids.sort_unstable();

    if !target_db.confirm_migration(plan)? {
        bail!("target import read-back did not match its sanitized fingerprint");
    }
    audit.target_confirmed = true;

    carry_prefs(audit)
        .context("client preferences were not carried; the source is intact, rerun the move")?;

    let cleanup = source_db
        .cleanup_migration(&plan.bundle)
        .map_err(|error| anyhow!("source cleanup is pending after target confirmation: {error}"))?;
    audit.source_deleted = cleanup.source_deleted;
    Ok(())
}

fn referenced_session_ids(
    bundle: &MigrationBundle,
) -> std::result::Result<BTreeSet<String>, String> {
    let mut ids = BTreeSet::new();
    for group in &bundle.groups {
        for tab in &group.tabs {
            pane_session_ids(&tab.pane_sessions, &mut ids).map_err(|error| {
                format!(
                    "group {:?} tab {} has invalid pane_sessions: {error}",
                    group.name, tab.ordinal
                )
            })?;
        }
    }
    ids.extend(
        bundle
            .dispatches
            .iter()
            .filter_map(|dispatch| dispatch.session_id.clone()),
    );
    Ok(ids)
}

fn pane_session_ids(raw: &str, ids: &mut BTreeSet<String>) -> std::result::Result<(), String> {
    if raw.trim().is_empty() {
        return Ok(());
    }
    let value = serde_json::from_str::<Value>(raw)
        .map_err(|_| "pane_sessions is not valid JSON".to_string())?;
    match value {
        Value::String(id) => {
            if id.is_empty() {
                return Err("legacy session id is empty".to_string());
            }
            ids.insert(id);
        }
        Value::Object(entries) => {
            for (pane, entry) in entries {
                let Value::Object(session) = entry else {
                    return Err(format!("pane {pane:?} entry is not an object"));
                };
                let Some(id) = session.get("session").and_then(Value::as_str) else {
                    return Err(format!("pane {pane:?} session is missing or not a string"));
                };
                if id.is_empty() {
                    return Err(format!("pane {pane:?} session id is empty"));
                }
                let provider = match session.get("provider") {
                    None => None,
                    Some(Value::String(provider)) => Some(provider.as_str()),
                    Some(_) => return Err(format!("pane {pane:?} provider is not a string")),
                };
                if provider.is_none_or(|provider| provider == "daemon") {
                    ids.insert(id.to_string());
                }
            }
        }
        _ => return Err("top-level value must be a string or object".to_string()),
    }
    Ok(())
}

fn live_session_ids(
    sessions: &[SessionInfo],
    references: &BTreeSet<String>,
    worktree: &str,
) -> BTreeSet<String> {
    sessions
        .iter()
        .filter(|session| {
            session.exited_at_ms.is_none()
                && (session.worktree.as_deref() == Some(worktree)
                    || references.contains(&session.id))
        })
        .map(|session| session.id.clone())
        .collect()
}

fn live_move_refusal(live_ids: &BTreeSet<String>, kill: bool) -> Option<&'static str> {
    (!live_ids.is_empty() && !kill).then_some("live source sessions found; rerun with --kill")
}

async fn kill_and_relist(
    control: &dyn MigrationControl,
    live_ids: &BTreeSet<String>,
    references: &BTreeSet<String>,
    worktree: &str,
    audit: &mut MigrationAudit,
) -> Result<()> {
    kill_and_relist_with_timeout(
        control,
        live_ids,
        references,
        worktree,
        audit,
        KILL_CONFIRM_TIMEOUT,
        KILL_CONFIRM_POLL,
    )
    .await
}

async fn kill_and_relist_with_timeout(
    control: &dyn MigrationControl,
    live_ids: &BTreeSet<String>,
    references: &BTreeSet<String>,
    worktree: &str,
    audit: &mut MigrationAudit,
    timeout: Duration,
    poll: Duration,
) -> Result<()> {
    for id in live_ids {
        control
            .kill(id)
            .await
            .with_context(|| format!("kill source daemon session {id}"))?;
        audit.killed_ids.push(id.clone());
    }

    // The control API acknowledges once Kill is queued. Actor teardown then
    // publishes a tombstone and removes the live row asynchronously, so one
    // immediate re-list can legitimately observe the old row. Keep the source
    // migration fence held and wait a bounded interval for that authoritative
    // transition; target import still cannot start while any source is live.
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let after = control
            .sessions()
            .await
            .context("confirm source daemon sessions were killed")?;
        let survivors = live_session_ids(&after, references, worktree);
        if survivors.is_empty() {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            bail!(
                "source daemon sessions survived --kill: {}",
                survivors.into_iter().collect::<Vec<_>>().join(", ")
            );
        }
        tokio::time::sleep(poll.min(remaining)).await;
    }
}

/// List a source daemon only when its active DB registry says one is live.
/// A live registry row that cannot be reached is a fail-closed condition: the
/// migration cannot safely prove that a referenced session has stopped.
async fn source_daemon(
    db: &Db,
    referenced: &BTreeSet<String>,
) -> Result<(Option<Box<dyn MigrationControl>>, Vec<SessionInfo>)> {
    let scopes = crate::daemon::scope_aliases();
    let now = now_ms();
    let rows = db.daemons()?;
    let registered = scoped_daemons(&rows, &scopes);
    let mut live_registered = Vec::new();
    for scope in &scopes {
        live_registered.extend(db.live_daemons(
            scope,
            now,
            thegn_svc::control::client::DAEMON_HEARTBEAT_TTL_MS,
        )?);
    }
    let live_daemon = migration_fenced_daemon(&live_registered)?;
    if live_daemon.is_none() {
        if !referenced.is_empty()
            && let Some(daemon) = registered.iter().max_by_key(|daemon| daemon.heartbeat_at)
        {
            let daemon = migration_fenced_daemon(std::slice::from_ref(daemon))?
                .expect("one selected registry row");
            let client = Box::new(ControlClient::new(
                thegn_svc::control::client::ControlAddr::Unix(daemon.endpoint.clone().into()),
            ));
            let sessions = checked_sessions(client.as_ref()).await.with_context(
                || "source daemon is registered but unreachable while referenced sessions exist",
            )?;
            return Ok((Some(client), sessions));
        }
        return Ok((None, Vec::new()));
    }

    let daemon = live_daemon.expect("checked above");
    let client = Box::new(ControlClient::new(
        thegn_svc::control::client::ControlAddr::Unix(daemon.endpoint.clone().into()),
    ));
    let sessions = checked_sessions(client.as_ref())
        .await
        .context("source daemon is registered but unreachable; refusing migration")?;
    Ok((Some(client), sessions))
}

fn scoped_daemons(rows: &[DaemonRow], scopes: &[String]) -> Vec<DaemonRow> {
    rows.iter()
        .filter(|daemon| scopes.contains(&daemon.scope))
        .cloned()
        .collect()
}

/// Select the one daemon whose session roster migration can trust. An older
/// daemon does not honor the per-worktree file fence, and multiple live rows
/// cannot be reduced to one roster without hiding sessions from the others.
fn migration_fenced_daemon(daemons: &[DaemonRow]) -> Result<Option<&DaemonRow>> {
    if daemons.len() > 1 {
        bail!("multiple source daemons are registered; stop them before migrating a session");
    }
    let Some(daemon) = daemons.first() else {
        return Ok(None);
    };
    if !daemon
        .version
        .ends_with(crate::daemon::SESSION_MIGRATION_FENCE_VERSION_SUFFIX)
    {
        bail!(
            "source daemon predates session migration fencing; restart it before migrating a session"
        );
    }
    Ok(Some(daemon))
}

async fn checked_sessions(control: &dyn MigrationControl) -> Result<Vec<SessionInfo>> {
    control.health().await?;
    control
        .sessions()
        .await
        .context("list source daemon sessions")
}

async fn notify_target(
    target_db_path: &Path,
    target_db: &Db,
    source_profile: &str,
    target_profile: &str,
    worktree: &str,
) -> NotificationAudit {
    let Some(addr) = discover_target_daemon(target_db_path, target_db, now_ms()) else {
        return NotificationAudit {
            status: "unavailable".to_string(),
            warning: Some("target daemon is not registered".to_string()),
        };
    };
    let client = Box::new(ControlClient::new(addr));
    let note = thegn_svc::control::PushedNote {
        title: "Session migrated".to_string(),
        body: format!("{worktree}: {source_profile} → {target_profile}"),
        urgency: None,
        source: Some("session_migration".to_string()),
        kind: None,
        // Preserve the legacy host-global scope for migration notices.
        worktree: None,
        automation_origin: None,
    };
    notify_with_control(client.as_ref(), note, &target_daemon_scopes(target_db_path)).await
}

/// Registry scopes a target-profile daemon may be registered under: the
/// current `v1-<digest>` identity of its state dir first, then the legacy raw
/// path spelling a pre-upgrade daemon used (UTF-8 paths only), matching
/// `crate::daemon::scope_aliases` for the active profile.
fn target_daemon_scopes(target_db_path: &Path) -> Vec<String> {
    let Some(state_dir) = target_db_path.parent() else {
        return Vec::new();
    };
    let mut scopes = vec![thegn_core::config_daemon::state_scope_identity(state_dir)];
    if let Some(legacy) = state_dir.to_str() {
        scopes.push(legacy.to_owned());
    }
    scopes
}

fn discover_target_daemon(
    target_db_path: &Path,
    target_db: &dyn ControlStore,
    now_ms: i64,
) -> Option<thegn_svc::control::client::ControlAddr> {
    target_daemon_scopes(target_db_path)
        .iter()
        .find_map(|scope| thegn_svc::control::client::discover(target_db, scope, now_ms))
}

async fn notify_with_control(
    control: &dyn MigrationControl,
    note: thegn_svc::control::PushedNote,
    scopes: &[String],
) -> NotificationAudit {
    if let Err(error) = control.health().await {
        return NotificationAudit {
            status: "unavailable".to_string(),
            warning: Some(format!("target daemon is unreachable: {error}")),
        };
    }
    if let Err(error) = control.verify_scope(scopes).await {
        return NotificationAudit {
            status: "unavailable".to_string(),
            warning: Some(format!(
                "target daemon scope could not be verified: {error}"
            )),
        };
    }
    match control.notify_push(&note).await {
        Ok(_) => NotificationAudit {
            status: "sent".to_string(),
            warning: None,
        },
        Err(error) => NotificationAudit {
            status: "failed".to_string(),
            warning: Some(format!("target notification failed: {error}")),
        },
    }
}

fn report(audit: &MigrationAudit, json: bool) -> Result<()> {
    if json {
        return super::emit_json(audit);
    }
    outln!("{}", human_report(audit));
    Ok(())
}

fn human_report(audit: &MigrationAudit) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "session migration{}",
        if audit.dry_run { " (dry-run)" } else { "" }
    ));
    lines.push(format!(
        "  source profile: {}",
        terminal_safe(&audit.source_profile)
    ));
    lines.push(format!(
        "  target profile: {}",
        terminal_safe(&audit.target_profile)
    ));
    lines.push(format!("  worktree: {}", terminal_safe(&audit.worktree)));
    lines.push(format!(
        "  groups: {}",
        if audit.groups.is_empty() {
            "(none)".to_string()
        } else {
            audit
                .groups
                .iter()
                .map(|group| terminal_safe(group))
                .collect::<Vec<_>>()
                .join(", ")
        }
    ));
    lines.push(format!(
        "  rows: worktrees={} tab_groups={} group_tabs={} ui_state={} dispatches={} notes={}",
        audit.counts.worktrees,
        audit.counts.tab_groups,
        audit.counts.group_tabs,
        audit.counts.ui_state,
        audit.counts.dispatches,
        audit.counts.dispatch_notes
    ));
    lines.push(format!("  live IDs: {}", display_ids(&audit.live_ids)));
    lines.push(format!("  killed IDs: {}", display_ids(&audit.killed_ids)));
    lines.push(format!("  target committed: {}", audit.target_committed));
    lines.push(format!("  target confirmed: {}", audit.target_confirmed));
    lines.push(format!("  source deleted: {}", audit.source_deleted));
    lines.push(format!("  resumed: {}", audit.resumed));
    lines.push(format!("  include history: {}", audit.include_history));
    lines.push(format!(
        "  opaque payload warning: {}",
        audit.opaque_payload_warning
    ));
    lines.push(format!(
        "  client prefs: {} (pins={} collapsed={})",
        audit.client_prefs.status, audit.client_prefs.pins, audit.client_prefs.collapsed
    ));
    if let Some(warning) = &audit.client_prefs.warning {
        lines.push(format!("  prefs warning: {}", terminal_safe(warning)));
    }
    lines.push(format!("  notification: {}", audit.notification.status));
    if let Some(warning) = &audit.notification.warning {
        lines.push(format!("  warning: {}", terminal_safe(warning)));
    }
    if let Some(error) = &audit.error {
        lines.push(format!("  error: {}", terminal_safe(error)));
    }
    lines.join("\n")
}

fn display_ids(ids: &[String]) -> String {
    if ids.is_empty() {
        "(none)".to_string()
    } else {
        ids.iter()
            .map(|id| terminal_safe(id))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Keep untrusted paths, group names, daemon ids, and transport errors from
/// injecting terminal control sequences or forging additional audit lines.
fn terminal_safe(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch.is_control() {
            out.extend(ch.escape_default());
        } else {
            out.push(ch);
        }
    }
    out
}

fn fail(audit: &mut MigrationAudit, json: bool, message: &str, retryable: bool) -> Result<()> {
    audit.error = Some(message.to_string());
    report(audit, json)?;
    if retryable {
        Err(anyhow::Error::new(super::Retryable(anyhow!(
            message.to_string()
        ))))
    } else {
        bail!(message.to_string())
    }
}

/// `Db::open_at` takes the concrete SQLite file. Named profiles have a
/// self-contained state root. The default profile retains the legacy XDG path;
/// `default_state_home` must be captured before a named source reroots the
/// process's `XDG_STATE_HOME`.
fn profile_db_path(paths: &ProfilePaths, default_state_home: &Path) -> PathBuf {
    if paths.is_default() {
        default_state_home.join("thegn/thegn.db")
    } else {
        paths.root.join("state/thegn/thegn.db")
    }
}

/// Opens a profile database without writing it, accounting for committed
/// changes that a short CLI may leave in its WAL. The core opener selects the
/// immutable or WAL-aware view and refuses an unindexed WAL.
fn dry_run_open_at(path: &Path, role: &str) -> Result<Option<Db>> {
    Db::open_read_only_current_at(path).with_context(|| {
        format!(
            "open {role} profile database read-only at {} (or run the move without --dry-run)",
            path.display()
        )
    })
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| thegn_core::time_policy::saturating_i64(duration.as_millis()))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use thegn_core::session_migration::{
        MigrationCleanupResult, MigrationDispatch, MigrationGroup, MigrationImportResult,
        MigrationNote, MigrationPlan, MigrationTab, MigrationTarget, make_bundle,
    };

    fn wal_sidecar(path: &Path) -> PathBuf {
        let mut name = path.as_os_str().to_owned();
        name.push("-wal");
        PathBuf::from(name)
    }

    fn shm_sidecar(path: &Path) -> PathBuf {
        let mut name = path.as_os_str().to_owned();
        name.push("-shm");
        PathBuf::from(name)
    }

    #[derive(Clone, Default)]
    struct FakeControl {
        health_error: Option<String>,
        scope_error: Option<String>,
        listings: Arc<Mutex<Vec<Vec<SessionInfo>>>>,
        sticky_listing: Vec<SessionInfo>,
        killed: Arc<Mutex<Vec<String>>>,
        notifications: Arc<Mutex<Vec<String>>>,
    }

    impl MigrationControl for FakeControl {
        fn health(&self) -> BoxFuture<'_, Result<()>> {
            let error = self.health_error.clone();
            Box::pin(async move {
                match error {
                    Some(error) => bail!(error),
                    None => Ok(()),
                }
            })
        }

        fn verify_scope(&self, _scopes: &[String]) -> BoxFuture<'_, Result<()>> {
            let error = self.scope_error.clone();
            Box::pin(async move {
                match error {
                    Some(error) => bail!(error),
                    None => Ok(()),
                }
            })
        }

        fn sessions(&self) -> BoxFuture<'_, Result<Vec<SessionInfo>>> {
            let listings = Arc::clone(&self.listings);
            let sticky = self.sticky_listing.clone();
            Box::pin(async move { Ok(listings.lock().unwrap().pop().unwrap_or(sticky)) })
        }

        fn kill(&self, session: &str) -> BoxFuture<'_, Result<()>> {
            let killed = Arc::clone(&self.killed);
            let session = session.to_string();
            Box::pin(async move {
                killed.lock().unwrap().push(session);
                Ok(())
            })
        }

        fn notify_push(&self, note: &thegn_svc::control::PushedNote) -> BoxFuture<'_, Result<i64>> {
            let notifications = Arc::clone(&self.notifications);
            let body = note.body.clone();
            Box::pin(async move {
                notifications.lock().unwrap().push(body);
                Ok(1)
            })
        }
    }

    #[derive(Clone)]
    struct FakeStore {
        events: Arc<Mutex<Vec<&'static str>>>,
        import_error: Option<String>,
        confirm: bool,
        cleanup_error: Option<String>,
    }

    impl FakeStore {
        fn new(events: Arc<Mutex<Vec<&'static str>>>) -> Self {
            Self {
                events,
                import_error: None,
                confirm: true,
                cleanup_error: None,
            }
        }

        fn record(&self, event: &'static str) {
            self.events.lock().unwrap().push(event);
        }
    }

    impl SessionMigrationStore for FakeStore {
        fn migration_snapshot(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: &str,
        ) -> Result<MigrationBundle> {
            bail!("unused fake snapshot")
        }

        fn migration_target_snapshot(&self, _: &str, _: &str) -> Result<MigrationTarget> {
            bail!("unused fake target snapshot")
        }

        fn import_migration(&self, _: &MigrationPlan) -> Result<MigrationImportResult> {
            self.record("target_import");
            if let Some(error) = &self.import_error {
                bail!(error.clone())
            }
            Ok(MigrationImportResult {
                counts: MigrationCounts::default(),
                dispatch_id_map: Default::default(),
                fingerprint: "fingerprint".into(),
            })
        }

        fn confirm_migration(&self, _: &MigrationPlan) -> Result<bool> {
            self.record("target_confirm");
            Ok(self.confirm)
        }

        fn cleanup_migration(&self, _: &MigrationBundle) -> Result<MigrationCleanupResult> {
            self.record("source_cleanup");
            if let Some(error) = &self.cleanup_error {
                bail!(error.clone())
            }
            Ok(MigrationCleanupResult {
                source_deleted: true,
                ..Default::default()
            })
        }
    }

    fn empty_plan() -> MigrationPlan {
        let bundle = make_bundle(
            "source",
            "target",
            "default",
            "/worktree",
            None,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::<MigrationNote>::new(),
            None,
            None,
        );
        MigrationPlan {
            fingerprint: bundle.fingerprint(),
            bundle,
            target: MigrationTarget::default(),
            resumed: false,
            history: HistoryPolicy::Drop,
        }
    }

    fn live_session(id: &str, worktree: &str) -> SessionInfo {
        SessionInfo {
            id: id.into(),
            worktree: Some(worktree.into()),
            ..Default::default()
        }
    }

    #[test]
    fn live_sessions_refuse_without_kill() {
        let live = BTreeSet::from(["daemon-1".to_string()]);
        assert_eq!(
            live_move_refusal(&live, false),
            Some("live source sessions found; rerun with --kill")
        );
        assert_eq!(live_move_refusal(&live, true), None);
    }

    #[tokio::test]
    async fn control_seam_waits_for_async_kill_teardown_before_import() {
        let control = FakeControl {
            listings: Arc::new(Mutex::new(vec![
                Vec::new(),
                vec![live_session("daemon-1", "/worktree")],
            ])),
            ..Default::default()
        };
        let refs = BTreeSet::from(["daemon-1".to_string()]);
        let mut audit = MigrationAudit::new("source", "target", "/worktree", false);

        kill_and_relist(
            &control,
            &BTreeSet::from(["daemon-1".to_string()]),
            &refs,
            "/worktree",
            &mut audit,
        )
        .await
        .unwrap();
        assert_eq!(*control.killed.lock().unwrap(), vec!["daemon-1"]);
        assert_eq!(audit.killed_ids, vec!["daemon-1"]);
    }

    #[tokio::test]
    async fn control_seam_fails_closed_when_killed_session_never_tombstones() {
        let still_live = live_session("daemon-1", "/worktree");
        let control = FakeControl {
            sticky_listing: vec![still_live],
            ..Default::default()
        };
        let refs = BTreeSet::from(["daemon-1".to_string()]);
        let mut audit = MigrationAudit::new("source", "target", "/worktree", false);

        let error = kill_and_relist_with_timeout(
            &control,
            &BTreeSet::from(["daemon-1".to_string()]),
            &refs,
            "/worktree",
            &mut audit,
            Duration::from_millis(10),
            Duration::from_millis(1),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("survived --kill"), "{error:#}");
        assert_eq!(audit.killed_ids, vec!["daemon-1"]);
    }

    #[test]
    fn unreachable_control_fails_closed() {
        let control = FakeControl {
            health_error: Some("socket unavailable".into()),
            ..Default::default()
        };
        let error = futures::executor::block_on(checked_sessions(&control)).unwrap_err();
        assert!(error.to_string().contains("socket unavailable"));
    }

    #[test]
    fn migration_refuses_unfenced_or_ambiguous_source_daemons() {
        let daemon = |id: &str, version: &str| DaemonRow {
            daemon_id: id.into(),
            pid: 1,
            scope: "/state".into(),
            endpoint: format!("/run/{id}.sock"),
            tcp_addr: None,
            control_origin: None,
            hostname: "host".into(),
            version: version.into(),
            started_at: 1,
            heartbeat_at: 1,
        };
        let current = daemon(
            "current",
            &format!(
                "0.1.0{}",
                crate::daemon::SESSION_MIGRATION_FENCE_VERSION_SUFFIX
            ),
        );
        assert_eq!(
            migration_fenced_daemon(std::slice::from_ref(&current))
                .unwrap()
                .map(|row| row.daemon_id.as_str()),
            Some("current")
        );

        let old = daemon("old", "0.1.0");
        let error = migration_fenced_daemon(&[old]).unwrap_err();
        assert!(error.to_string().contains("predates"));
        let error = migration_fenced_daemon(&[current.clone(), current]).unwrap_err();
        assert!(error.to_string().contains("multiple source daemons"));
    }

    #[test]
    fn legacy_scope_row_reaches_migration_fence() {
        let legacy = DaemonRow {
            daemon_id: "pre-upgrade".into(),
            pid: 1,
            scope: "/state/a".into(),
            endpoint: "/run/thegn/daemon.sock".into(),
            tcp_addr: None,
            control_origin: None,
            hostname: "host".into(),
            version: "0.1.0".into(),
            started_at: 1,
            heartbeat_at: 1,
        };
        let aliases = vec!["v1-current-identity".into(), "/state/a".into()];
        let matching = scoped_daemons(&[legacy], &aliases);
        let error = migration_fenced_daemon(&matching).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("predates session migration fencing")
        );
    }

    #[test]
    fn target_commit_precedes_source_cleanup() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let source = FakeStore::new(Arc::clone(&events));
        let target = FakeStore::new(Arc::clone(&events));
        let mut audit = MigrationAudit::new("source", "target", "/worktree", false);

        commit_target_then_cleanup(&source, &target, &empty_plan(), &mut audit, &mut |_| Ok(()))
            .unwrap();
        assert_eq!(
            *events.lock().unwrap(),
            vec!["target_import", "target_confirm", "source_cleanup"]
        );
        assert!(audit.target_committed);
        assert!(audit.target_confirmed);
        assert!(audit.source_deleted);
    }

    #[test]
    fn client_prefs_are_carried_after_confirmation_and_before_source_cleanup() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let source = FakeStore::new(Arc::clone(&events));
        let target = FakeStore::new(Arc::clone(&events));
        let mut audit = MigrationAudit::new("source", "target", "/worktree", false);
        let log = Arc::clone(&events);

        commit_target_then_cleanup(&source, &target, &empty_plan(), &mut audit, &mut |_| {
            log.lock().unwrap().push("prefs_carry");
            Ok(())
        })
        .unwrap();
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "target_import",
                "target_confirm",
                "prefs_carry",
                "source_cleanup"
            ]
        );
    }

    #[test]
    fn a_failed_prefs_carry_leaves_the_source_intact_and_the_move_retryable() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let source = FakeStore::new(Arc::clone(&events));
        let target = FakeStore::new(Arc::clone(&events));
        let mut audit = MigrationAudit::new("source", "target", "/worktree", false);

        let error =
            commit_target_then_cleanup(&source, &target, &empty_plan(), &mut audit, &mut |_| {
                bail!("disk full")
            })
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("client preferences were not carried"));
        assert!(message.contains("disk full"));
        assert_eq!(
            *events.lock().unwrap(),
            vec!["target_import", "target_confirm"]
        );
        assert!(audit.target_confirmed);
        assert!(!audit.source_deleted);
    }

    #[test]
    fn the_human_and_json_audit_report_the_prefs_leg() {
        let mut audit = MigrationAudit::new("source", "target", "/worktree", false);
        audit.client_prefs.status = "carried".into();
        audit.client_prefs.pins = 2;
        audit.client_prefs.collapsed = 1;
        audit.client_prefs.warning = Some("careful\nforged".into());
        let human = human_report(&audit);
        assert!(human.contains("client prefs: carried (pins=2 collapsed=1)"));
        assert!(human.contains("prefs warning: careful\\nforged"));
        let json = serde_json::to_value(&audit).unwrap();
        assert_eq!(json["client_prefs"]["status"], "carried");
        assert_eq!(json["client_prefs"]["pins"], 2);
    }

    #[test]
    fn readback_failure_is_reported_before_source_cleanup() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let source = FakeStore::new(Arc::clone(&events));
        let target = FakeStore {
            confirm: false,
            ..FakeStore::new(Arc::clone(&events))
        };
        let mut audit = MigrationAudit::new("source", "target", "/worktree", false);

        let error = commit_target_then_cleanup(
            &source,
            &target,
            &empty_plan(),
            &mut audit,
            &mut |_| Ok(()),
        )
        .unwrap_err();
        assert!(error.to_string().contains("read-back"));
        assert_eq!(
            *events.lock().unwrap(),
            vec!["target_import", "target_confirm"]
        );
        assert!(audit.target_committed);
        assert!(!audit.target_confirmed);
        assert!(!audit.source_deleted);
    }

    #[test]
    fn cleanup_failure_leaves_retryable_target_confirmation() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let source = FakeStore {
            cleanup_error: Some("database busy".into()),
            ..FakeStore::new(Arc::clone(&events))
        };
        let target = FakeStore::new(Arc::clone(&events));
        let mut audit = MigrationAudit::new("source", "target", "/worktree", false);

        let error = commit_target_then_cleanup(
            &source,
            &target,
            &empty_plan(),
            &mut audit,
            &mut |_| Ok(()),
        )
        .unwrap_err();
        assert!(error.to_string().contains("database busy"));
        assert!(audit.target_confirmed);
        assert!(!audit.source_deleted);
    }

    #[test]
    fn notification_failure_is_a_warning_after_confirmed_move() {
        let control = FakeControl {
            health_error: Some("target daemon unavailable".into()),
            ..Default::default()
        };
        let note = thegn_svc::control::PushedNote {
            title: "Session migrated".into(),
            body: "body".into(),
            urgency: None,
            source: Some("session_migration".into()),
            kind: None,
            worktree: None,
            automation_origin: None,
        };

        let notification = futures::executor::block_on(notify_with_control(&control, note, &[]));
        assert_eq!(notification.status, "unavailable");
        assert!(notification.warning.unwrap().contains("unavailable"));
    }

    #[test]
    fn foreign_scope_target_receives_no_notification() {
        let control = FakeControl {
            scope_error: Some("foreign daemon scope".into()),
            ..Default::default()
        };
        let note = thegn_svc::control::PushedNote {
            title: "Session migrated".into(),
            body: "sensitive worktree and profile names".into(),
            urgency: None,
            source: Some("session_migration".into()),
            kind: None,
            worktree: None,
            automation_origin: None,
        };

        let notification =
            futures::executor::block_on(notify_with_control(&control, note, &["expected".into()]));
        assert_eq!(notification.status, "unavailable");
        assert!(control.notifications.lock().unwrap().is_empty());
    }

    fn target_daemon_row(scope: String, endpoint: &Path) -> DaemonRow {
        DaemonRow {
            daemon_id: "target".into(),
            pid: 1,
            scope,
            endpoint: endpoint.to_string_lossy().into_owned(),
            tcp_addr: None,
            control_origin: None,
            hostname: "build-host-1".into(),
            version: "test".into(),
            started_at: 1_000,
            heartbeat_at: 2_000,
        }
    }

    #[test]
    fn target_notification_discovers_a_daemon_under_its_current_scope_identity() {
        // A current daemon registers under `v1-<digest>` of its state dir, not
        // the raw path; discovery under only the raw path never found it, so
        // every move reported "target daemon is not registered".
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state/thegn");
        let db_path = state_dir.join("thegn.db");
        let endpoint = dir.path().join("target.sock");
        let db = Db::open_memory().unwrap();
        db.put_daemon(&target_daemon_row(
            thegn_core::config_daemon::state_scope_identity(&state_dir),
            &endpoint,
        ))
        .unwrap();

        assert!(discover_target_daemon(&db_path, &db, 2_001).is_some());
    }

    #[test]
    fn target_notification_still_discovers_a_legacy_scope_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state/thegn");
        let db_path = state_dir.join("thegn.db");
        let endpoint = dir.path().join("target.sock");
        let db = Db::open_memory().unwrap();
        db.put_daemon(&target_daemon_row(
            state_dir.to_str().unwrap().to_owned(),
            &endpoint,
        ))
        .unwrap();

        assert!(discover_target_daemon(&db_path, &db, 2_001).is_some());
        let other = dir.path().join("other/state/thegn/thegn.db");
        assert!(discover_target_daemon(&other, &db, 2_001).is_none());
    }

    #[test]
    fn default_target_db_uses_the_pre_rerooted_state_home() {
        let custom_state = PathBuf::from("/tmp/thegn-custom-state");
        let target = ProfilePaths {
            name: "default".into(),
            root: PathBuf::from("/tmp/thegn-custom-dir"),
        };

        assert_eq!(
            profile_db_path(&target, &custom_state),
            custom_state.join("thegn/thegn.db")
        );
        assert_ne!(
            profile_db_path(&target, &custom_state),
            thegn_core::util::home().join(".local/state/thegn/thegn.db")
        );
    }

    #[test]
    fn pane_session_ids_only_accept_daemon_sessions() {
        let mut ids = BTreeSet::new();
        pane_session_ids(
            r#"{"0":{"provider":"daemon","session":"daemon-1"},"1":{"provider":"sprites","session":"remote-1"}}"#,
            &mut ids,
        )
        .unwrap();
        assert_eq!(ids.into_iter().collect::<Vec<_>>(), vec!["daemon-1"]);
    }

    #[test]
    fn audit_does_not_serialize_opaque_payloads() {
        let bundle = MigrationBundle {
            source_profile: "source".into(),
            target_profile: "target".into(),
            session_name: "default".into(),
            worktree_path: "/worktree".into(),
            worktree: None,
            groups: vec![MigrationGroup {
                session_name: "default".into(),
                name: "group".into(),
                kind: "worktree".into(),
                worktree: "/worktree".into(),
                ordinal: 0,
                active_tab: 0,
                tabs: vec![MigrationTab {
                    session_name: "default".into(),
                    group_name: "group".into(),
                    ordinal: 0,
                    title: "1".into(),
                    pane_tree: "SECRET_CMD".into(),
                    focused_pane: 0,
                    pane_cwds: "SECRET_CWD".into(),
                    pane_cmds: "SECRET_COMMAND".into(),
                    pane_sessions: "SECRET_SESSION".into(),
                    scrollback_snapshot: "SECRET_SCROLLBACK".into(),
                }],
            }],
            ui_state: Vec::new(),
            ui_state_in_prefs: false,
            dispatches: vec![MigrationDispatch {
                source_id: 1,
                issue_id: "issue".into(),
                worktree_path: "/worktree".into(),
                agent_name: "agent".into(),
                dispatched_at_ms: 0,
                status: "queued".into(),
                stage: None,
                parent_id: None,
                session_id: Some("SECRET_DAEMON".into()),
                artifact_path: Some("SECRET_ARTIFACT".into()),
                note: Some("SECRET_NOTE".into()),
                chunk_path: Some("SECRET_CHUNK".into()),
                report: Some("SECRET_REPORT".into()),
                chunk_scope: Some("SECRET_SCOPE".into()),
            }],
            notes: vec![thegn_core::session_migration::MigrationNote {
                source_id: 1,
                dispatch_id: 1,
                created_at_ms: 1,
                text: "SECRET_NOTE_ROW".into(),
            }],
            pin_state: Some("SECRET_PIN".into()),
            pin_updated_at: None,
        };
        let mut audit = MigrationAudit::new("source", "target", "/worktree", false);
        fill_bundle_audit(&mut audit, &bundle, HistoryPolicy::Drop);
        assert_eq!(audit.counts.dispatch_notes, 0);
        fill_bundle_audit(&mut audit, &bundle, HistoryPolicy::Include);
        assert_eq!(audit.counts.dispatch_notes, 1);
        let encoded = serde_json::to_string(&audit).unwrap();
        for secret in [
            "SECRET_CMD",
            "SECRET_CWD",
            "SECRET_COMMAND",
            "SECRET_SESSION",
            "SECRET_SCROLLBACK",
            "SECRET_DAEMON",
            "SECRET_ARTIFACT",
            "SECRET_NOTE",
            "SECRET_NOTE_ROW",
            "SECRET_CHUNK",
            "SECRET_REPORT",
            "SECRET_SCOPE",
            "SECRET_PIN",
        ] {
            assert!(!encoded.contains(secret), "audit leaked {secret}");
        }
    }

    #[test]
    fn fill_bundle_audit_does_not_clone_large_scrollback() {
        const PAYLOAD_BYTES: usize = 1024 * 1024;
        let mut tab = migration_tab(0, "");
        tab.scrollback_snapshot = "s".repeat(PAYLOAD_BYTES);
        let bundle = migration_bundle_with_tabs(vec![tab]);
        for policy in [HistoryPolicy::Drop, HistoryPolicy::Include] {
            let mut audit = MigrationAudit::new("source", "target", "/worktree", false);
            let (_, counts) = crate::proc_workload_alloc::measure(|| {
                fill_bundle_audit(&mut audit, &bundle, policy);
            });
            assert_eq!(audit.counts.group_tabs, 1);
            assert_eq!(audit.counts.dispatch_notes, 0);
            assert!(
                counts.requested_bytes < (PAYLOAD_BYTES / 4) as u64,
                "{policy:?} audit allocated {} bytes for a {PAYLOAD_BYTES}-byte scrollback payload",
                counts.requested_bytes
            );
        }
    }

    #[test]
    fn dry_run_reports_opaque_payload_warning_in_human_and_json_modes() {
        let audit = MigrationAudit::new("source", "target", "/worktree", true);
        let human = human_report(&audit);
        assert!(human.contains(HISTORY_DROPPED_NOTICE));

        let json = serde_json::to_value(&audit).unwrap();
        assert_eq!(
            json["opaque_payload_warning"].as_str(),
            Some(HISTORY_DROPPED_NOTICE)
        );
        assert!(
            json["opaque_payload_warning"]
                .as_str()
                .unwrap()
                .contains("history is dropped by default")
        );

        let mut include_audit = MigrationAudit::new("source", "target", "/worktree", true);
        include_audit.include_history = true;
        include_audit.opaque_payload_warning = OPAQUE_PAYLOAD_WARNING.to_string();
        assert!(human_report(&include_audit).contains(OPAQUE_PAYLOAD_WARNING));
    }

    #[test]
    fn audit_names_the_history_mode() {
        let mut audit = MigrationAudit::new("source", "target", "/worktree", true);
        let dropped = serde_json::to_value(&audit).unwrap();
        assert_eq!(dropped["include_history"], false);
        assert_eq!(
            dropped["opaque_payload_warning"].as_str(),
            Some(HISTORY_DROPPED_NOTICE)
        );

        audit.include_history = true;
        audit.opaque_payload_warning = OPAQUE_PAYLOAD_WARNING.to_string();
        let included = serde_json::to_value(&audit).unwrap();
        assert_eq!(included["include_history"], true);
        assert_eq!(
            included["opaque_payload_warning"].as_str(),
            Some(OPAQUE_PAYLOAD_WARNING)
        );
    }

    #[test]
    fn human_audit_escapes_terminal_controls_and_forged_lines() {
        let mut audit = MigrationAudit::new("source", "target", "/worktree\nforged", false);
        audit.groups = vec!["group\rforged".into()];
        audit.live_ids = vec!["id\x1b]0;owned\x07".into()];
        audit.notification.warning = Some("warning\nforged".into());
        audit.error = Some("error\x1b[31mred".into());

        let human = human_report(&audit);
        assert!(!human.contains('\x1b'));
        assert!(!human.contains("\nforged"));
        assert!(human.contains("/worktree\\nforged"));
        assert!(human.contains("group\\rforged"));
        assert!(human.contains("id\\u{1b}]0;owned\\u{7}"));
        assert!(human.contains("warning\\nforged"));
    }

    #[test]
    fn source_owner_blocks_default_and_named_move_before_database_open() {
        for name in ["default", "work"] {
            let root = std::env::temp_dir().join(format!(
                "tg-move-owner-{name}-{}-{}",
                std::process::id(),
                thegn_core::util::now()
            ));
            std::fs::create_dir_all(root.join("run")).unwrap();
            let lock_path = root.join("run/thegn.lock");
            let owner = std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&lock_path)
                .unwrap();
            owner.try_lock().unwrap();
            let source = ProfilePaths {
                name: name.into(),
                root: root.clone(),
            };
            let mut database_opens = 0;
            let result = source_migration_guard(&source, "/worktree", false);
            if result.is_ok() {
                database_opens += 1;
            }
            assert!(result.is_err(), "{name} owner must block migration");
            assert_eq!(database_opens, 0, "{name} DBs must not open");
            drop(owner);
            let _ = std::fs::remove_dir_all(&root); // best-effort: test cleanup
        }
    }

    #[test]
    fn dry_run_source_probe_preserves_missing_root() {
        let root = std::env::temp_dir().join(format!(
            "tg-move-dry-fence-{}-{}",
            std::process::id(),
            thegn_core::util::now()
        ));
        let source = ProfilePaths {
            name: "default".into(),
            root: root.clone(),
        };
        let guard = source_migration_guard(&source, "/worktree", true).unwrap();
        assert!(guard.is_none());
        assert!(
            !root.exists(),
            "dry-run must not create migration lock files"
        );
    }

    fn migration_tab(ordinal: i64, pane_sessions: &str) -> MigrationTab {
        MigrationTab {
            session_name: "default".into(),
            group_name: "bad-group".into(),
            ordinal,
            title: ordinal.to_string(),
            pane_tree: String::new(),
            focused_pane: 0,
            pane_cwds: String::new(),
            pane_cmds: String::new(),
            pane_sessions: pane_sessions.into(),
            scrollback_snapshot: String::new(),
        }
    }

    fn migration_bundle_with_tabs(tabs: Vec<MigrationTab>) -> MigrationBundle {
        MigrationBundle {
            source_profile: "source".into(),
            target_profile: "target".into(),
            session_name: "default".into(),
            worktree_path: "/worktree".into(),
            worktree: None,
            groups: vec![MigrationGroup {
                session_name: "default".into(),
                name: "bad-group".into(),
                kind: "worktree".into(),
                worktree: "/worktree".into(),
                ordinal: 0,
                active_tab: 0,
                tabs,
            }],
            ui_state: Vec::new(),
            ui_state_in_prefs: false,
            dispatches: Vec::new(),
            notes: Vec::new(),
            pin_state: None,
            pin_updated_at: None,
        }
    }

    #[test]
    fn malformed_pane_sessions_fail_closed() {
        for raw in [
            "{",
            "[1]",
            "42",
            "null",
            "true",
            r#"{"0": 5}"#,
            r#"{"0": {"provider": "daemon"}}"#,
            r#"{"0": {"session": 7}}"#,
            r#"{"0": {"session": ""}}"#,
            r#"{"0": {"session": "id", "provider": 7}}"#,
            "\"\"",
        ] {
            let mut ids = BTreeSet::new();
            assert!(pane_session_ids(raw, &mut ids).is_err(), "accepted {raw:?}");
        }
    }

    #[test]
    fn valid_pane_sessions_still_parse() {
        for raw in ["", "   ", "{}"] {
            let mut ids = BTreeSet::new();
            pane_session_ids(raw, &mut ids).unwrap();
            assert!(ids.is_empty(), "unexpected ids for {raw:?}: {ids:?}");
        }

        let mut legacy_ids = BTreeSet::new();
        pane_session_ids(r#""daemon-1""#, &mut legacy_ids).unwrap();
        assert_eq!(legacy_ids, BTreeSet::from(["daemon-1".to_string()]));

        let mut object_ids = BTreeSet::new();
        pane_session_ids(
            r#"{"0":{"provider":"daemon","session":"daemon-1"},"1":{"provider":"sprites","session":"remote-1"},"2":{"session":"daemon-2"}}"#,
            &mut object_ids,
        )
        .unwrap();
        assert_eq!(
            object_ids,
            BTreeSet::from(["daemon-1".to_string(), "daemon-2".to_string()])
        );
    }

    #[test]
    fn referenced_ids_refuse_a_bundle_with_one_bad_tab() {
        let bundle = migration_bundle_with_tabs(vec![
            migration_tab(0, r#"{"0":{"session":"daemon-1"}}"#),
            migration_tab(4, "{"),
        ]);
        let result = referenced_session_ids(&bundle);
        assert!(matches!(
            result,
            Err(error) if error.contains("bad-group") && error.contains("tab 4")
                && error.contains("not valid JSON") && !error.contains("{")
        ));
    }

    fn wal_fixture() -> (tempfile::TempDir, PathBuf, rusqlite::Connection) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state/thegn/thegn.db");
        drop(Db::open_at(&path).unwrap());

        let writer = rusqlite::Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "PRAGMA wal_checkpoint(TRUNCATE);
                 PRAGMA journal_mode = WAL;
                 PRAGMA wal_autocheckpoint = 0;
                 INSERT INTO worktrees (worktree,session_name,tab_name,repo_path,branch,agent,created_at,location,env_name)
                 VALUES ('/wal-only','default','g','/wal-only','b','a',1,'local','default');",
            )
            .unwrap();
        (dir, path, writer)
    }

    fn directory_entries(path: &Path) -> BTreeSet<PathBuf> {
        std::fs::read_dir(path)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect()
    }

    #[test]
    fn dry_run_open_reads_rows_held_only_in_the_wal() {
        let (_dir, path, writer) = wal_fixture();
        let state_dir = path.parent().unwrap();
        let before_bytes = std::fs::read(&path).unwrap();
        let before_entries = directory_entries(state_dir);

        let target = dry_run_open_at(&path, "target")
            .unwrap()
            .unwrap()
            .migration_target_snapshot("default", "/wal-only")
            .unwrap();

        assert!(target.worktree.is_some());
        assert_eq!(std::fs::read(&path).unwrap(), before_bytes);
        assert_eq!(directory_entries(state_dir), before_entries);
        drop(writer);
    }

    #[test]
    fn dry_run_open_immutable_view_misses_wal_rows() {
        let (_dir, path, writer) = wal_fixture();
        let result = Db::open_read_only_at(&path)
            .unwrap()
            .unwrap()
            .migration_target_snapshot("default", "/wal-only");
        assert!(matches!(
            result,
            Err(_) | Ok(MigrationTarget { worktree: None, .. })
        ));
        drop(writer);
    }

    #[test]
    fn dry_run_open_refuses_a_wal_without_its_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thegn.db");
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE marker(value TEXT);
                 PRAGMA wal_checkpoint(TRUNCATE);",
            )
            .unwrap();
        drop(writer);

        let shm = shm_sidecar(&path);
        if shm.exists() {
            std::fs::remove_file(&shm).unwrap();
        }
        std::fs::write(wal_sidecar(&path), b"not empty").unwrap();

        let result = dry_run_open_at(&path, "target");
        assert!(matches!(result, Err(error)
            if format!("{error:#}").contains("write-ahead log")
                && format!("{error:#}").contains(path.to_str().unwrap())));
    }

    #[test]
    fn dry_run_open_uses_the_immutable_view_without_a_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thegn.db");
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer
            .execute_batch("CREATE TABLE marker(value TEXT);")
            .unwrap();
        drop(writer);
        let wal = wal_sidecar(&path);
        let shm = shm_sidecar(&path);
        let journal = PathBuf::from(format!("{}-journal", path.display()));
        for sidecar in [&wal, &shm, &journal] {
            if sidecar.exists() {
                std::fs::remove_file(sidecar).unwrap();
            }
        }

        assert!(dry_run_open_at(&path, "target").unwrap().is_some());
        assert!(!wal.exists());
        assert!(!shm.exists());
        assert!(!journal.exists());
    }

    #[test]
    fn dry_run_open_missing_file_is_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            dry_run_open_at(&dir.path().join("missing.db"), "target")
                .unwrap()
                .is_none()
        );
    }
}
