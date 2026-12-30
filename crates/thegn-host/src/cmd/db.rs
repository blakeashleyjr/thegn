//! State database maintenance command.

use anyhow::{Context, Result};
use clap::Subcommand;
use serde::Serialize;
use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;
use std::time::SystemTime;
use thegn_core::db::Db;
use thegn_core::outln;
use thegn_core::{
    AutoVacuum, DbSpace, HostRoom, MaintenanceStep, NOTIFICATION_READ_RETENTION_SECS, msg,
    plan_maintenance,
};

const CHUNK_PAGES: u32 = 1024;
const MIB: u64 = 1024 * 1024;
/// How long `thegn db vacuum` waits for a UI's maintenance pass to finish.
const LOCK_WAIT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Subcommand)]
pub enum Action {
    /// Reclaim unused pages from the state database.
    Vacuum {
        /// Show the planned operation without writing to the database.
        #[arg(long)]
        dry_run: bool,
        /// Emit one machine-readable JSON report.
        #[arg(long)]
        json: bool,
    },
    /// Remove dead worktree rows and expired database recovery copies.
    Tidy {
        /// Apply the listed cleanup. Without this flag, only show the plan.
        #[arg(long)]
        apply: bool,
        /// Emit one machine-readable JSON report.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TidyBackup {
    pub kind: &'static str,
    pub name: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TidyReport {
    pub worktrees: Vec<String>,
    pub backups: Vec<TidyBackup>,
    pub removed_worktrees: Vec<String>,
    pub removed_backups: Vec<String>,
    /// Backups apply mode could not recheck or remove, with the reason. One
    /// bad entry never stops the rest of the cleanup.
    pub failed_backups: Vec<TidyFailure>,
    pub applied: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TidyFailure {
    pub name: String,
    pub error: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct VacuumReport {
    pub before: DbSpace,
    pub after: DbSpace,
    pub mode_before: AutoVacuum,
    pub mode_after: AutoVacuum,
    pub freed_bytes: u64,
    pub pruned_notifications: usize,
    pub pruned_semantic_rows: u64,
    pub pruned_cache_keys: usize,
    pub dry_run: bool,
    /// Why a conversion was refused (low disk), with the need/free numbers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<Refusal>,
}

/// A conversion `thegn db vacuum` declined to start.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Refusal {
    pub reason: &'static str,
    pub need_bytes: u64,
    pub free_bytes: u64,
}

pub fn run(action: Action) -> Result<()> {
    match action {
        Action::Tidy { apply, json } => {
            let state_dir = thegn_core::util::xdg_state_home().join("thegn");
            let _lease = if apply {
                Some(crate::db_maintain::maintenance_lock_within(LOCK_WAIT)?)
            } else {
                None
            };
            let db_path = thegn_core::db::state_db_path();
            let db = if apply {
                Db::open_existing_write_at(&db_path)?
            } else {
                open_read_only_current_or_immutable(&db_path)?
            };
            // Maintenance never trusts the per-process integrity memo.
            if let Some(db) = &db {
                db.verify_integrity(&db_path)?;
            }
            let report =
                tidy_report_locked(db.as_ref(), &state_dir, apply, thegn_core::util::now())?;
            let failed = report.failed_backups.len();
            if json {
                super::emit_json(&report)?;
                return tidy_failures_result(failed);
            }
            for worktree in &report.worktrees {
                outln!(
                    "worktree row: {}",
                    thegn_core::terminal_text::display_text(worktree)
                );
            }
            for backup in &report.backups {
                outln!(
                    "{}: {} ({} bytes)",
                    backup.kind,
                    thegn_core::terminal_text::display_text(&backup.name),
                    backup.bytes
                );
            }
            if apply {
                outln!(
                    "removed {} worktree rows and {} backup copies",
                    report.removed_worktrees.len(),
                    report.removed_backups.len()
                );
                for failure in &report.failed_backups {
                    msg::warn(&format!(
                        "could not remove {}: {}",
                        thegn_core::terminal_text::display_text(&failure.name),
                        thegn_core::terminal_text::display_text(&failure.error)
                    ));
                }
            }
            tidy_failures_result(failed)
        }
        Action::Vacuum { dry_run, json } => {
            let db = if dry_run {
                Db::open_read_only_current()?
                    .ok_or_else(|| anyhow::anyhow!("state database does not exist yet"))?
            } else {
                Db::open()?
            };
            // Maintenance never trusts the per-process integrity memo.
            db.verify_integrity(&thegn_core::db::state_db_path())?;
            let startup_pruned = if dry_run {
                0
            } else {
                db.startup_pruned_notifications()
            };
            let before = db.space()?;
            if !json {
                outln!(
                    "before: {} MB ({} MB reclaimable, auto_vacuum {})",
                    before.file_bytes().div_ceil(MIB),
                    before.free_bytes().div_ceil(MIB),
                    mode_name(before.auto_vacuum)
                );
            }
            let room = db_room(&db);
            let mut report = vacuum_report(&db, dry_run)?;
            report.pruned_notifications += startup_pruned;
            if json && dry_run {
                msg::info(&format!(
                    "plan: {}",
                    plan_name(plan_maintenance(&before, room, 1))
                ));
            }
            if json {
                return super::emit_json(&report);
            }
            if dry_run {
                outln!("plan: {}", plan_name(plan_maintenance(&before, room, 1)));
            } else {
                outln!(
                    "after: {} MB (freed {} MB, auto_vacuum {})",
                    report.after.file_bytes().div_ceil(MIB),
                    report.freed_bytes.div_ceil(MIB),
                    mode_name(report.mode_after)
                );
                outln!(
                    "pruned {} expired read notifications",
                    report.pruned_notifications
                );
                outln!(
                    "pruned {} stale semantic rows and {} orphaned cache keys",
                    report.pruned_semantic_rows,
                    report.pruned_cache_keys
                );
            }
            Ok(())
        }
    }
}

/// Open the current state DB read-only, falling back to the immutable view
/// (which ignores the WAL) when a crashed process left a non-empty WAL without
/// its `-shm` index. Used by previews that must never write the database.
fn open_read_only_current_or_immutable(path: &Path) -> Result<Option<Db>> {
    match Db::open_read_only_current_at(path) {
        Err(error)
            if matches!(
                error.downcast_ref::<thegn_core::db::ReadOnlyOpenError>(),
                Some(thegn_core::db::ReadOnlyOpenError::WalWithoutIndex { .. })
            ) =>
        {
            tracing::debug!(%error, "falling back to the immutable read-only view");
            Db::open_read_only_at(path)
        }
        other => other,
    }
}

/// How many notifications the writable open is about to prune at startup, so
/// the report can include them. The count is advisory: a database the
/// read-only view cannot open or query (no schema yet, a snapshot torn by a
/// concurrent writer) counts as zero instead of failing the maintenance run,
/// and the writable open that follows reports any real fault.
#[cfg(test)]
fn startup_prunable_notifications(path: &Path, now: i64) -> usize {
    let counted = open_read_only_current_or_immutable(path).and_then(|db| match db {
        Some(db) => db.expired_read_notification_count(now),
        None => Ok(0),
    });
    match counted {
        Ok(count) => count,
        Err(error) => {
            tracing::debug!(%error, "could not count notifications awaiting the startup prune");
            0
        }
    }
}

fn tidy_failures_result(failed: usize) -> Result<()> {
    if failed == 0 {
        Ok(())
    } else {
        anyhow::bail!("{failed} backup copies could not be removed")
    }
}

#[cfg(test)]
fn tidy_report_with(
    db: Option<&Db>,
    state_dir: &Path,
    apply: bool,
    lock: impl FnOnce() -> Result<std::fs::File>,
    now: i64,
) -> Result<TidyReport> {
    let _lock = if apply { Some(lock()?) } else { None };
    tidy_report_locked(db, state_dir, apply, now)
}

fn tidy_report_locked(
    db: Option<&Db>,
    state_dir: &Path,
    apply: bool,
    now: i64,
) -> Result<TidyReport> {
    let worktrees = match db {
        Some(db) => match db.orphaned_worktree_rows() {
            Err(error) if error.to_string().contains("no such table: worktrees") => {
                return Err(crate::public_refusal(concat!(
                    "the checkpointed state database has no worktree schema; open thegn once ",
                    "to recover the database before previewing tidy"
                )));
            }
            result => result?,
        },
        None => Vec::new(),
    };
    let candidates = tidy_backup_candidates(state_dir, now)?;
    let backups = candidates
        .iter()
        .map(|candidate| candidate.report.clone())
        .collect();
    if !apply {
        return Ok(TidyReport {
            worktrees,
            backups,
            removed_worktrees: Vec::new(),
            removed_backups: Vec::new(),
            failed_backups: Vec::new(),
            applied: false,
        });
    }
    let removed_worktrees = match db {
        Some(db) => db.remove_orphaned_worktree_rows(&worktrees)?,
        None if worktrees.is_empty() => Vec::new(),
        None => anyhow::bail!("state database does not exist yet"),
    };
    let (removed_backups, failed_backups) = remove_backup_candidates(&candidates);
    Ok(TidyReport {
        worktrees,
        backups,
        removed_worktrees,
        removed_backups,
        failed_backups,
        applied: true,
    })
}

/// Recheck and remove each planned backup. A candidate that vanished since
/// the plan is skipped; any other per-entry error is collected so the rest of
/// the cleanup still runs and the report says what was removed.
fn remove_backup_candidates(candidates: &[BackupCandidate]) -> (Vec<String>, Vec<TidyFailure>) {
    remove_backup_candidates_with(candidates, |_| {})
}

fn remove_backup_candidates_with(
    candidates: &[BackupCandidate],
    mut after_metadata: impl FnMut(&BackupCandidate),
) -> (Vec<String>, Vec<TidyFailure>) {
    let mut removed = Vec::new();
    let mut failed = Vec::new();
    for backup in candidates {
        match remove_backup_candidate(backup, || after_metadata(backup)) {
            Ok(true) => removed.push(backup.report.name.clone()),
            Ok(false) => {}
            Err(error) => failed.push(TidyFailure {
                name: backup.report.name.clone(),
                error: format!("{error:#}"),
            }),
        }
    }
    (removed, failed)
}

/// `Ok(true)` when the backup was removed, `Ok(false)` when it was skipped
/// because it vanished or no longer matches the plan.
fn remove_backup_candidate(
    backup: &BackupCandidate,
    after_metadata: impl FnOnce(),
) -> Result<bool> {
    let path = backup.directory.join(&backup.file_name);
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).with_context(|| format!("recheck state backup {}", path.display()));
        }
    };
    let expected_type_matches = match backup.report.kind {
        "live-backup" => metadata.is_dir(),
        "pre-migration" => metadata.is_file(),
        _ => false,
    };
    if !thegn_core::fsperm::owned_by_current_user(&metadata)
        || metadata.modified().ok() != Some(backup.modified)
        || !backup.identity_matches(&metadata)
        || !expected_type_matches
    {
        return Ok(false);
    }
    after_metadata();
    let contains_alias = match crate::platform::contains_live_state_alias(&path, &backup.directory)
    {
        Ok(contains_alias) => contains_alias,
        Err(error) if candidate_gone_after_not_found(&path, &error)? => return Ok(false),
        Err(error) => {
            return Err(error).with_context(|| format!("recheck state backup {}", path.display()));
        }
    };
    if contains_alias {
        return Ok(false);
    }
    let current_size = if backup.report.kind == "live-backup" {
        match directory_size(&path) {
            Ok(size) => size,
            Err(error) if candidate_gone_after_not_found(&path, &error)? => return Ok(false),
            Err(error) => return Err(error),
        }
    } else {
        metadata.len()
    };
    if current_size != backup.report.bytes {
        return Ok(false);
    }
    let result = match backup.report.kind {
        "live-backup" => std::fs::remove_dir_all(&path),
        "pre-migration" => std::fs::remove_file(&path),
        _ => return Ok(false),
    };
    match result {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("remove state backup {}", path.display())),
    }
}

/// Treat a traversal `NotFound` as a vanished backup only when its own path
/// has disappeared. A missing child inside a still-present backup stays an
/// error and is reported to the caller.
fn candidate_gone_after_not_found(path: &Path, error: &anyhow::Error) -> Result<bool> {
    let is_not_found = error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|io_error| io_error.kind() == std::io::ErrorKind::NotFound);
    if !is_not_found {
        return Ok(false);
    }
    match std::fs::symlink_metadata(path) {
        Err(candidate_error) if candidate_error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Ok(_) => Ok(false),
        Err(candidate_error) => Err(candidate_error.into()),
    }
}

struct BackupCandidate {
    report: TidyBackup,
    directory: std::path::PathBuf,
    file_name: OsString,
    modified: SystemTime,
    identity: Option<(u64, u64)>,
}

impl BackupCandidate {
    fn identity_matches(&self, metadata: &std::fs::Metadata) -> bool {
        crate::platform::state_backup_identity(metadata) == self.identity
    }
}

fn tidy_backup_candidates(state_dir: &Path, now: i64) -> Result<Vec<BackupCandidate>> {
    tidy_backup_candidates_with(state_dir, now, directory_size)
}

/// `measure` sizes one live-backup directory. It runs only for the backups
/// that survive the age and newest-copy filters: a recursive walk of a copy
/// that is kept anyway would be wasted on every `thegn db tidy`. A candidate
/// that vanished before its measurement is discarded, matching the apply
/// recheck.
fn tidy_backup_candidates_with(
    state_dir: &Path,
    now: i64,
    measure: impl FnMut(&Path) -> Result<u64>,
) -> Result<Vec<BackupCandidate>> {
    tidy_backup_candidates_with_hooks(state_dir, now, |_| {}, measure)
}

fn tidy_backup_candidates_with_hooks(
    state_dir: &Path,
    now: i64,
    mut after_listed: impl FnMut(&Path),
    mut measure: impl FnMut(&Path) -> Result<u64>,
) -> Result<Vec<BackupCandidate>> {
    let root = match state_dir.canonicalize() {
        Ok(root) => root,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("resolve {}", state_dir.display()));
        }
    };
    let entries = match std::fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("list {}", state_dir.display())),
    };
    let cutoff_secs = u64::try_from(now.saturating_sub(7 * 86_400)).unwrap_or(0);
    let cutoff = std::time::UNIX_EPOCH + Duration::from_secs(cutoff_secs);
    let mut found: Vec<(BackupCandidate, SystemTime)> = Vec::new();
    for entry in entries {
        let entry = entry?;
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy().into_owned();
        let path = root.join(&file_name);
        after_listed(&path);
        // The state directory is live: a running thegn creates and removes
        // lock, journal and temporary files here. An entry that vanished
        // since it was listed is not a backup to plan for.
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("inspect {}", path.display()));
            }
        };
        if !thegn_core::fsperm::owned_by_current_user(&metadata) {
            continue;
        }
        let kind = if name.starts_with("live-backup-") && metadata.is_dir() {
            "live-backup"
        } else if name.starts_with("thegn.db.pre-migrate-")
            && name.ends_with(".bak")
            && metadata.is_file()
        {
            "pre-migration"
        } else {
            continue;
        };
        if crate::platform::contains_live_state_alias(&path, &root)? {
            continue;
        }
        let Some(modified) = metadata.modified().ok() else {
            continue;
        };
        found.push((
            BackupCandidate {
                report: TidyBackup {
                    kind,
                    name,
                    // A live backup is measured after filtering, below.
                    bytes: if kind == "live-backup" {
                        0
                    } else {
                        metadata.len()
                    },
                },
                directory: root.clone(),
                file_name,
                modified,
                identity: crate::platform::state_backup_identity(&metadata),
            },
            modified,
        ));
    }
    let newest: std::collections::HashMap<&'static str, SystemTime> =
        ["live-backup", "pre-migration"]
            .into_iter()
            .filter_map(|kind| {
                found
                    .iter()
                    .filter(|(backup, _)| backup.report.kind == kind)
                    .map(|(_, mtime)| *mtime)
                    .max()
                    .map(|mtime| (kind, mtime))
            })
            .collect();
    let mut candidates: Vec<BackupCandidate> = found
        .into_iter()
        .filter(|(backup, modified)| {
            *modified < cutoff
                && newest
                    .get(backup.report.kind)
                    .is_some_and(|latest| latest != modified)
        })
        .map(|(backup, _)| backup)
        .collect();
    candidates.sort_by(|a, b| {
        a.report
            .kind
            .cmp(b.report.kind)
            .then_with(|| a.file_name.cmp(&b.file_name))
    });
    let mut sized = Vec::with_capacity(candidates.len());
    for mut candidate in candidates {
        if candidate.report.kind == "live-backup" {
            let path = candidate.directory.join(&candidate.file_name);
            match measure(&path) {
                Ok(bytes) => candidate.report.bytes = bytes,
                Err(error) if candidate_gone_after_not_found(&path, &error)? => continue,
                Err(error) => return Err(error),
            }
        }
        sized.push(candidate);
    }
    Ok(sized)
}

fn directory_size(path: &Path) -> Result<u64> {
    let entries = std::fs::read_dir(path)
        .with_context(|| format!("measure state backup {}", path.display()))?;
    let mut total = 0_u64;
    for entry in entries {
        let entry = entry?;
        let child = entry.path();
        let metadata = std::fs::symlink_metadata(&child)
            .with_context(|| format!("measure state backup entry {}", child.display()))?;
        if metadata.is_file() {
            total = total.saturating_add(metadata.len());
        } else if metadata.is_dir() {
            total = total.saturating_add(directory_size(&child)?);
        }
    }
    Ok(total)
}

fn db_room(db: &Db) -> HostRoom {
    db.file_path()
        .map(|path| crate::db_maintain::host_room(&path))
        .unwrap_or_default()
}

/// Execute or preview the selected maintenance action and return its emitted report.
/// A real run first takes the shared maintenance lock (waiting at most
/// `LOCK_WAIT`) so it never overlaps a UI's automatic pass.
pub fn vacuum_report(db: &Db, dry_run: bool) -> Result<VacuumReport> {
    vacuum_report_with(
        db,
        dry_run,
        || crate::db_maintain::maintenance_lock_within(LOCK_WAIT),
        db_room(db),
    )
}

fn vacuum_report_with(
    db: &Db,
    dry_run: bool,
    lock: impl FnOnce() -> Result<std::fs::File>,
    room: HostRoom,
) -> Result<VacuumReport> {
    let before = db.space()?;
    if dry_run {
        return Ok(VacuumReport {
            before,
            after: before,
            mode_before: before.auto_vacuum,
            mode_after: before.auto_vacuum,
            freed_bytes: 0,
            pruned_notifications: 0,
            pruned_semantic_rows: 0,
            pruned_cache_keys: 0,
            dry_run: true,
            refused: None,
        });
    }
    let _lock = lock()?;
    let before = db.space()?;

    // A running UI instance may prune concurrently; the bounded pruning
    // transactions are idempotent and SQLite's busy timeout handles overlap.
    let mut progress_slices = 0_usize;
    let (pruned_semantic_rows, pruned_cache_keys) = db
        .prune_stale_caches_to_end(4096, &mut |scanned| {
            progress_slices += 1;
            if progress_slices.is_multiple_of(64) {
                msg::info(&format!("scanned {scanned} semantic rows"));
            }
        })
        .context("pruning stale cache rows")
        .map_err(map_busy)?;

    // Manual runs ignore the automatic size ceiling and attempt budget; only
    // free space can refuse a conversion.
    let mut refused = None;
    let (after, pruned_notifications) = if before.auto_vacuum != AutoVacuum::Incremental
        && let Some((need_bytes, free_bytes)) = conversion_shortfall(&before, room)
    {
        msg::warn(&format!(
            "not converting: needs {} MB free, {} MB available",
            need_bytes.div_ceil(MIB),
            free_bytes / MIB
        ));
        refused = Some(Refusal {
            reason: "low_disk",
            need_bytes,
            free_bytes,
        });
        let pruned = db.prune_notifications(NOTIFICATION_READ_RETENTION_SECS)?;
        (db.space()?, pruned)
    } else if before.auto_vacuum != AutoVacuum::Incremental {
        msg::info(
            "converting to incremental auto-vacuum (full VACUUM; a running thegn pauses DB writes until it finishes)...",
        );
        let pruned = db.prune_notifications(NOTIFICATION_READ_RETENTION_SECS)?;
        let conversion = db
            .convert_to_incremental(Duration::from_secs(30))
            .map_err(map_busy)?;
        (conversion.after, pruned)
    } else {
        let pruned = db.prune_notifications(NOTIFICATION_READ_RETENTION_SECS)?;
        let total = db.space()?.freelist_count;
        let mut freed = 0_u64;
        loop {
            let chunk = db.incremental_vacuum(CHUNK_PAGES).map_err(map_busy)?;
            freed += chunk;
            if chunk == 0 {
                break;
            }
            msg::info(&format!("freed {freed}/{total} pages"));
        }
        if freed > 0 {
            match db.checkpoint_truncate() {
                Ok(truncated) => tracing::debug!(truncated, "WAL checkpoint after vacuum"),
                Err(error) => tracing::debug!(%error, "WAL checkpoint after vacuum failed"),
            }
        }
        (db.space()?, pruned)
    };
    Ok(VacuumReport {
        before,
        after,
        mode_before: before.auto_vacuum,
        mode_after: after.auto_vacuum,
        freed_bytes: before.file_bytes().saturating_sub(after.file_bytes()),
        pruned_notifications,
        pruned_semantic_rows,
        pruned_cache_keys,
        dry_run: false,
        refused,
    })
}

/// The free space a manual conversion lacks, as `(need, free)`. Uses the
/// planner's `LowDisk` verdict; a legacy DB over the automatic ceiling (which
/// the planner reports as `TooLargeForAuto`) gets the same two checks here.
fn conversion_shortfall(space: &DbSpace, room: HostRoom) -> Option<(u64, u64)> {
    match plan_maintenance(space, room, 1) {
        MaintenanceStep::LowDisk {
            need_bytes,
            free_bytes,
        } => Some((need_bytes, free_bytes)),
        MaintenanceStep::TooLargeForAuto { .. } => {
            let need = thegn_core::conversion_needs_bytes(space);
            match (room.db_fs_free, room.tmp_free) {
                (Some(free), _) if free < need => Some((need, free)),
                (_, Some(free)) if free < space.live_bytes() => Some((space.live_bytes(), free)),
                _ => None,
            }
        }
        _ => None,
    }
}

fn map_busy(error: anyhow::Error) -> anyhow::Error {
    let vacuum_busy = error
        .downcast_ref::<thegn_core::VacuumError>()
        .is_some_and(|error| matches!(error, thegn_core::VacuumError::Busy));
    let sqlite_busy = error.chain().any(|cause| {
        cause
            .downcast_ref::<rusqlite::Error>()
            .is_some_and(|error| match error {
                rusqlite::Error::SqliteFailure(code, _) => matches!(
                    code.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ),
                _ => false,
            })
    });
    if vacuum_busy || sqlite_busy {
        anyhow::anyhow!("the state database is busy; retry")
    } else {
        error
    }
}

fn mode_name(mode: AutoVacuum) -> &'static str {
    match mode {
        AutoVacuum::None => "none",
        AutoVacuum::Full => "full",
        AutoVacuum::Incremental => "incremental",
    }
}

fn plan_name(step: MaintenanceStep) -> String {
    match step {
        MaintenanceStep::Nothing => "no reclamation needed".into(),
        MaintenanceStep::Incremental { pages } => {
            format!("incremental vacuum (up to {pages} pages per round)")
        }
        MaintenanceStep::Convert => "convert to incremental auto-vacuum with a full VACUUM".into(),
        MaintenanceStep::TooLargeForAuto {
            live_bytes,
            free_bytes,
        } => format!(
            "manual conversion ({} MiB live, {} MiB reclaimable)",
            live_bytes.div_ceil(MIB),
            free_bytes.div_ceil(MIB)
        ),
        MaintenanceStep::LowDisk {
            need_bytes,
            free_bytes,
        } => format!(
            "no conversion: needs {} MB free, {} MB available",
            need_bytes.div_ceil(MIB),
            free_bytes / MIB
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::store::{NotificationStore, SemanticStore};

    fn seed_gone_semantic_row(db: &Db) {
        db.replace_file_entities(
            "/gone/wt/a.rs",
            &[thegn_core::store::SemEntityRow {
                id: "gone-entity".into(),
                file: "/gone/wt/a.rs".into(),
                name: "gone".into(),
                kind: thegn_core::semantic::EntityKind::Function,
                start_line: 1,
                end_line: 1,
                source_hash: "hash".into(),
            }],
        )
        .unwrap();
    }

    fn fixture() -> (tempfile::TempDir, Db) {
        let dir = tempfile::Builder::new().tempdir().unwrap();
        let db = Db::open_at(&dir.path().join("state.db")).unwrap();
        (dir, db)
    }

    #[cfg(unix)]
    #[test]
    fn tidy_dry_run_and_apply_preserve_live_state_and_newest_backups() {
        use std::fs::{self, File, OpenOptions};
        use std::time::{Duration as StdDuration, SystemTime};

        fn set_mtime(path: &Path, time: SystemTime) {
            let file = OpenOptions::new()
                .write(true)
                .open(path)
                .or_else(|_| File::open(path))
                .unwrap();
            file.set_times(std::fs::FileTimes::new().set_modified(time))
                .unwrap();
        }

        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        fs::create_dir_all(&state_dir).unwrap();
        let db_path = state_dir.join("thegn.db");
        let db = Db::open_at(&db_path).unwrap();

        let existing_folder = temp.path().join("existing-folder");
        fs::create_dir(&existing_folder).unwrap();
        let dead = temp.path().join("gone/dead").to_string_lossy().into_owned();
        let missing_empty = temp
            .path()
            .join("gone/empty-repo")
            .to_string_lossy()
            .into_owned();
        let missing_populated = temp
            .path()
            .join("gone/populated-repo")
            .to_string_lossy()
            .into_owned();
        let uncertain = temp
            .path()
            .join("not-a-directory/checkout")
            .to_string_lossy()
            .into_owned();
        let with_folder = existing_folder.to_string_lossy().into_owned();
        let active = temp
            .path()
            .join("gone/active")
            .to_string_lossy()
            .into_owned();
        let remote = temp
            .path()
            .join("remote/gone")
            .to_string_lossy()
            .into_owned();
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        for (worktree, repo_path) in [
            (&dead, None),
            (&missing_empty, Some("")),
            (&missing_populated, Some("/repo")),
            (&uncertain, Some("")),
            (&with_folder, Some("")),
            (&active, None),
        ] {
            conn.execute(
                "INSERT INTO worktrees(worktree, repo_path) VALUES(?1, ?2)",
                rusqlite::params![worktree, repo_path],
            )
            .unwrap();
        }
        std::fs::write(temp.path().join("not-a-directory"), b"file").unwrap();
        conn.execute(
            "INSERT INTO worktrees(worktree, repo_path, location) VALUES(?1, '', '{\"host\":\"builder\",\"path\":\"/gone\"}')",
            [&remote],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO agent_dispatches(issue_id, worktree_path, agent_name, dispatched_at_ms, status)
             VALUES('linear:THE-1', ?1, 'fixture', 0, 'running')",
            [&active],
        )
        .unwrap();
        drop(conn);

        let old = state_dir.join("live-backup-old");
        let newest_live = state_dir.join("live-backup-newest");
        for path in [&old, &newest_live] {
            fs::create_dir(path).unwrap();
            fs::write(path.join("copy"), b"db-copy").unwrap();
        }
        let old_pre = state_dir.join("thegn.db.pre-migrate-20200101T000000Z-v1.bak");
        let newest_pre = state_dir.join("thegn.db.pre-migrate-20200102T000000Z-v1.bak");
        fs::write(&old_pre, b"old").unwrap();
        fs::write(&newest_pre, b"newest").unwrap();
        let ancient: i64 = 1_700_000_000;
        let old_time = SystemTime::UNIX_EPOCH + StdDuration::from_secs(ancient as u64);
        let newer_time = SystemTime::UNIX_EPOCH + StdDuration::from_secs((ancient + 1) as u64);
        set_mtime(&old.join("copy"), old_time);
        set_mtime(&old, old_time);
        set_mtime(&newest_live.join("copy"), newer_time);
        set_mtime(&newest_live, newer_time);
        set_mtime(&old_pre, old_time);
        set_mtime(&newest_pre, newer_time);
        let newest_live_name = newest_live
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();

        let preview = tidy_report_with(
            Some(&db),
            &state_dir,
            false,
            || unreachable!("dry run does not take the lease"),
            ancient + 9 * 86_400,
        )
        .unwrap();
        assert_eq!(preview.worktrees, vec![dead.clone(), missing_empty.clone()]);
        assert_eq!(
            preview
                .backups
                .iter()
                .map(|item| item.name.as_str())
                .collect::<Vec<_>>(),
            vec![
                "live-backup-old",
                "thegn.db.pre-migrate-20200101T000000Z-v1.bak"
            ]
        );
        assert!(preview.backups.iter().all(|backup| backup.bytes > 0));
        assert!(db_path.exists());
        assert!(!Path::new(&dead).is_dir());
        let worktrees_before = {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            let mut stmt = conn
                .prepare("SELECT worktree FROM worktrees ORDER BY worktree")
                .unwrap();
            stmt.query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        assert!(worktrees_before.contains(&dead));
        assert!(worktrees_before.contains(&missing_empty));
        assert!(worktrees_before.contains(&missing_populated));
        assert!(worktrees_before.contains(&uncertain));
        assert!(worktrees_before.contains(&with_folder));
        assert!(worktrees_before.contains(&active));
        assert!(worktrees_before.contains(&remote));

        let lock_path = temp.path().join("db-maintain.lock");
        let applied = tidy_report_with(
            Some(&db),
            &state_dir,
            true,
            || {
                Ok(OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&lock_path)?)
            },
            ancient + 9 * 86_400,
        )
        .unwrap();
        assert_eq!(
            applied.removed_worktrees,
            vec![dead.clone(), missing_empty.clone()]
        );
        assert_eq!(
            applied.removed_backups,
            preview
                .backups
                .iter()
                .map(|backup| backup.name.clone())
                .collect::<Vec<_>>()
        );
        assert!(db_path.exists());
        let worktrees_after = {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            let mut stmt = conn
                .prepare("SELECT worktree FROM worktrees ORDER BY worktree")
                .unwrap();
            stmt.query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        assert!(!worktrees_after.contains(&dead));
        assert!(!worktrees_after.contains(&missing_empty));
        assert!(worktrees_after.contains(&missing_populated));
        assert!(worktrees_after.contains(&uncertain));
        assert!(worktrees_after.contains(&with_folder));
        assert!(worktrees_after.contains(&active));
        assert!(worktrees_after.contains(&remote));
        assert!(db_path.with_extension("db-wal").exists());
        assert!(db_path.with_extension("db-shm").exists());
        assert!(existing_folder.is_dir());
        assert!(
            db.worktrees_with_active_dispatch()
                .unwrap()
                .contains(&active)
        );
        assert!(newest_live.join("copy").exists());
        assert!(state_dir.join(newest_live_name).exists());
        assert!(newest_pre.exists());
        assert!(!old.exists());
        assert!(!old_pre.exists());
    }

    #[test]
    fn tidy_apply_skips_backup_vanishing_during_recheck_and_continues() {
        use std::time::{Duration as StdDuration, SystemTime};

        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        std::fs::create_dir(&state_dir).unwrap();
        let old_time = SystemTime::UNIX_EPOCH + StdDuration::from_secs(1_700_000_000);
        let names = [
            "thegn.db.pre-migrate-a.bak",
            "thegn.db.pre-migrate-b.bak",
            "thegn.db.pre-migrate-z.bak",
        ];
        for name in names {
            let path = state_dir.join(name);
            std::fs::write(&path, name.as_bytes()).unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_times(
                    std::fs::FileTimes::new().set_modified(if name.ends_with("z.bak") {
                        old_time + StdDuration::from_secs(1)
                    } else {
                        old_time
                    }),
                )
                .unwrap();
        }
        let candidates = tidy_backup_candidates(&state_dir, 1_800_000_000).unwrap();
        assert_eq!(candidates.len(), 2);

        let (removed, failed) = remove_backup_candidates_with(&candidates, |candidate| {
            if candidate.report.name == names[0] {
                std::fs::remove_file(candidate.directory.join(&candidate.file_name)).unwrap();
            }
        });
        assert_eq!(removed, vec![names[1].to_string()]);
        assert!(failed.is_empty(), "a vanished candidate is skipped");
        assert!(!state_dir.join(names[0]).exists());
        assert!(!state_dir.join(names[1]).exists());
        assert!(
            state_dir.join(names[2]).exists(),
            "newest copy is preserved"
        );
    }

    #[cfg(unix)]
    #[test]
    fn tidy_measures_only_the_live_backups_it_would_remove() {
        use std::time::{Duration as StdDuration, SystemTime};

        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let now: i64 = 1_800_000_000;
        // One expired copy, one copy younger than the retention window and the
        // newest copy. Only the first is a removal candidate.
        for (name, age_secs) in [
            ("live-backup-expired", 30 * 86_400_u64),
            ("live-backup-recent", 2 * 86_400),
            ("live-backup-newest", 86_400),
        ] {
            let path = state_dir.join(name);
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("copy"), b"db-copy").unwrap();
            let time = SystemTime::UNIX_EPOCH + StdDuration::from_secs(now as u64 - age_secs);
            std::fs::File::open(&path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(time))
                .unwrap();
        }

        let mut measured = Vec::new();
        let candidates = tidy_backup_candidates_with(&state_dir, now, |path| {
            measured.push(path.file_name().unwrap().to_string_lossy().into_owned());
            directory_size(path)
        })
        .unwrap();

        assert_eq!(
            candidates
                .iter()
                .map(|candidate| (candidate.report.name.as_str(), candidate.report.bytes))
                .collect::<Vec<_>>(),
            vec![("live-backup-expired", 7)]
        );
        assert_eq!(
            measured,
            vec!["live-backup-expired".to_string()],
            "a kept backup must not be walked for its size"
        );
    }

    #[cfg(unix)]
    #[test]
    fn tidy_skips_a_live_backup_that_vanishes_before_measuring_it() {
        use std::time::{Duration as StdDuration, SystemTime};

        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let now: i64 = 1_800_000_000;
        for (name, age_secs) in [
            ("live-backup-expired-a", 30 * 86_400_u64),
            ("live-backup-expired-b", 29 * 86_400),
            ("live-backup-newest", 86_400),
        ] {
            let path = state_dir.join(name);
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("copy"), b"db-copy").unwrap();
            let time = SystemTime::UNIX_EPOCH + StdDuration::from_secs(now as u64 - age_secs);
            std::fs::File::open(&path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(time))
                .unwrap();
        }

        let candidates = tidy_backup_candidates_with(&state_dir, now, |path| {
            if path.file_name().and_then(|name| name.to_str()) == Some("live-backup-expired-a") {
                std::fs::remove_dir_all(path).unwrap();
            }
            directory_size(path)
        })
        .unwrap();

        assert_eq!(
            candidates
                .iter()
                .map(|candidate| (candidate.report.name.as_str(), candidate.report.bytes))
                .collect::<Vec<_>>(),
            vec![("live-backup-expired-b", 7)]
        );
        assert!(!state_dir.join("live-backup-expired-a").exists());
        assert!(state_dir.join("live-backup-newest").exists());
    }

    #[cfg(unix)]
    #[test]
    fn tidy_measures_only_older_expired_live_backups_when_all_are_expired() {
        use std::time::{Duration as StdDuration, SystemTime};

        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        std::fs::create_dir_all(&state_dir).unwrap();
        let now: i64 = 1_800_000_000;
        for (name, age_secs) in [
            ("live-backup-older", 40 * 86_400_u64),
            ("live-backup-newest", 30 * 86_400),
        ] {
            let path = state_dir.join(name);
            std::fs::create_dir(&path).unwrap();
            std::fs::write(path.join("copy"), b"db-copy").unwrap();
            let time = SystemTime::UNIX_EPOCH + StdDuration::from_secs(now as u64 - age_secs);
            std::fs::File::open(&path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(time))
                .unwrap();
        }

        let mut measured = Vec::new();
        let candidates = tidy_backup_candidates_with(&state_dir, now, |path| {
            measured.push(path.file_name().unwrap().to_string_lossy().into_owned());
            directory_size(path)
        })
        .unwrap();

        assert_eq!(
            candidates
                .iter()
                .map(|candidate| (candidate.report.name.as_str(), candidate.report.bytes))
                .collect::<Vec<_>>(),
            vec![("live-backup-older", 7)]
        );
        assert_eq!(
            measured,
            vec!["live-backup-older".to_string()],
            "the newest expired copy is retained without a size walk"
        );
        assert!(state_dir.join("live-backup-newest").exists());
    }

    #[test]
    fn tidy_plan_skips_an_entry_that_vanishes_while_the_state_directory_is_listed() {
        use std::time::{Duration as StdDuration, SystemTime};

        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("state");
        std::fs::create_dir(&state_dir).unwrap();
        let old_time = SystemTime::UNIX_EPOCH + StdDuration::from_secs(1_700_000_000);
        for (name, age) in [
            ("thegn.db.pre-migrate-a.bak", 0),
            ("thegn.db.pre-migrate-z.bak", 1),
        ] {
            let path = state_dir.join(name);
            std::fs::write(&path, name.as_bytes()).unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_times(
                    std::fs::FileTimes::new().set_modified(old_time + StdDuration::from_secs(age)),
                )
                .unwrap();
        }
        // A file a running thegn removes mid-listing, e.g. an atomic-write temporary.
        let transient = state_dir.join("config-snapshot.tmp");
        std::fs::write(&transient, b"transient").unwrap();

        let mut vanished = false;
        let candidates = tidy_backup_candidates_with_hooks(
            &state_dir,
            1_800_000_000,
            |path| {
                if path.file_name() == transient.file_name() {
                    std::fs::remove_file(path).unwrap();
                    vanished = true;
                }
            },
            |_| Ok(0),
        )
        .expect("an unrelated entry vanishing must not fail the plan");
        assert!(vanished, "the transient entry was listed");
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.report.name.as_str())
                .collect::<Vec<_>>(),
            vec!["thegn.db.pre-migrate-a.bak"]
        );
    }

    #[test]
    fn vacuum_startup_count_never_fails_on_a_database_without_the_notification_schema() {
        let dir = tempfile::tempdir().unwrap();
        // No database yet: nothing to count.
        assert_eq!(
            startup_prunable_notifications(&dir.path().join("absent.db"), 1_800_000_000),
            0
        );
        // An existing file the first writable open still has to bootstrap.
        let path = dir.path().join("state.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE unrelated(id INTEGER PRIMARY KEY);")
            .unwrap();
        drop(conn);
        let read_only = open_read_only_current_or_immutable(&path).unwrap().unwrap();
        assert!(
            read_only
                .expired_read_notification_count(1_800_000_000)
                .is_err(),
            "fixture: the count query itself fails here"
        );
        drop(read_only);
        assert_eq!(startup_prunable_notifications(&path, 1_800_000_000), 0);

        // A real database still reports what the startup prune will remove.
        let (live_dir, db) = fixture();
        db.put_notification("assigned", "fixture", "old and read", "")
            .unwrap();
        let state = live_dir.path().join("state.db");
        let conn = rusqlite::Connection::open(&state).unwrap();
        conn.execute("UPDATE notifications SET read = 1, created_at_ms = 1", [])
            .unwrap();
        drop(conn);
        assert_eq!(startup_prunable_notifications(&state, 1_800_000_000), 1);
    }

    #[test]
    fn tidy_human_values_are_single_line_and_json_round_trips_original() {
        let original = "/tmp/worktree\nforged cleanup line";
        let shown = thegn_core::terminal_text::display_text(original);
        assert!(!shown.contains('\n'));
        let report = TidyReport {
            worktrees: vec![original.into()],
            backups: vec![],
            removed_worktrees: vec![],
            removed_backups: vec![],
            failed_backups: vec![],
            applied: false,
        };
        let json = super::super::serialize_terminal_json(&report).unwrap();
        let decoded: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded["worktrees"], serde_json::json!([original]));
    }

    #[test]
    fn dry_run_report_counts_pages_held_in_the_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        drop(Db::open_at(&path).unwrap());
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "PRAGMA wal_autocheckpoint = 0;
                 PRAGMA wal_checkpoint(TRUNCATE);
                 CREATE TABLE wal_pages(payload BLOB NOT NULL);
                 WITH RECURSIVE rows(n) AS (
                     SELECT 1 UNION ALL SELECT n + 1 FROM rows WHERE n < 200
                 )
                 INSERT INTO wal_pages(payload) SELECT randomblob(1024) FROM rows;",
            )
            .unwrap();

        let current = Db::open_read_only_current_at(&path).unwrap().unwrap();
        let current_report = vacuum_report(&current, true).unwrap();
        let immutable = Db::open_read_only_at(&path).unwrap().unwrap();
        let immutable_report = vacuum_report(&immutable, true).unwrap();

        assert!(
            current_report.before.page_count > immutable_report.before.page_count,
            "WAL-aware dry-run page count {} must exceed immutable page count {}",
            current_report.before.page_count,
            immutable_report.before.page_count
        );
        drop(immutable);
        drop(current);
        drop(writer);
    }

    #[test]
    fn dry_run_writes_nothing() {
        let (_dir, db) = fixture();
        let before = db.space().unwrap();
        db.put_notification("assigned", "fixture", "still here", "")
            .unwrap();
        seed_gone_semantic_row(&db);
        let with_notification = db.space().unwrap();
        let report = vacuum_report(&db, true).unwrap();
        assert_eq!(report.before, with_notification);
        assert_eq!(report.after, with_notification);
        assert_eq!(db.space().unwrap(), with_notification);
        assert_eq!(db.get_all_notifications(10).unwrap().len(), 1);
        assert_eq!(db.entities_under("/gone/wt").unwrap().len(), 1);
        assert_eq!(report.pruned_semantic_rows, 0);
        assert_eq!(report.pruned_cache_keys, 0);
        assert_eq!(before.auto_vacuum, AutoVacuum::Incremental);
        assert!(report.dry_run);
    }

    #[test]
    fn vacuum_prunes_stale_semantic_rows_before_reclaim() {
        let (dir, db) = fixture();
        seed_gone_semantic_row(&db);

        let report = vacuum_report_with(&db, false, temp_lock(&dir), HostRoom::default()).unwrap();

        assert!(report.pruned_semantic_rows >= 1);
        assert!(db.entities_under("/gone/wt").unwrap().is_empty());
        let encoded = serde_json::to_value(&report).unwrap();
        assert!(encoded.get("pruned_semantic_rows").is_some());
        assert!(encoded.get("pruned_cache_keys").is_some());
    }

    #[test]
    fn vacuum_json_reports_incremental_reclamation() {
        let (dir, db) = fixture();
        let report = vacuum_report_with(&db, false, temp_lock(&dir), HostRoom::default()).unwrap();
        assert_eq!(report.mode_before, AutoVacuum::Incremental);
        assert_eq!(report.mode_after, AutoVacuum::Incremental);
        assert_eq!(report.after.auto_vacuum, AutoVacuum::Incremental);
        assert!(!report.dry_run);
        let encoded = serde_json::to_value(&report).unwrap();
        assert_eq!(encoded["mode_before"], "incremental");
        assert_eq!(encoded["mode_after"], "incremental");
        assert!(encoded.get("pruned_notifications").is_some());
    }

    #[test]
    fn vacuum_json_reports_conversion() {
        use rusqlite::Connection;

        let dir = tempfile::Builder::new().tempdir().unwrap();
        let path = dir.path().join("state.db");
        drop(Db::open_at(&path).unwrap());
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA auto_vacuum=NONE; VACUUM;")
            .unwrap();
        drop(conn);

        let db = Db::open_at(&path).unwrap();
        let report = vacuum_report_with(&db, false, temp_lock(&dir), HostRoom::default()).unwrap();
        assert_eq!(report.mode_before, AutoVacuum::None);
        assert_eq!(report.mode_after, AutoVacuum::Incremental);
        let encoded = serde_json::to_value(&report).unwrap();
        assert_eq!(encoded["mode_before"], "none");
        assert_eq!(encoded["mode_after"], "incremental");
    }

    fn legacy_fixture() -> (tempfile::TempDir, Db) {
        let dir = tempfile::Builder::new().tempdir().unwrap();
        let path = dir.path().join("state.db");
        drop(Db::open_at(&path).unwrap());
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA auto_vacuum=NONE; VACUUM;")
            .unwrap();
        drop(conn);
        let db = Db::open_at(&path).unwrap();
        (dir, db)
    }

    fn temp_lock(dir: &tempfile::TempDir) -> impl FnOnce() -> Result<std::fs::File> + '_ {
        move || {
            crate::db_maintain::maintenance_lock_at_within(
                &dir.path().join("locks/db-maintain.lock"),
                Duration::from_millis(50),
            )
        }
    }

    #[test]
    fn vacuum_fails_when_another_thegn_holds_the_maintenance_lock() {
        let (dir, db) = fixture();
        seed_gone_semantic_row(&db);
        let holder = crate::db_maintain::maintenance_lock_at_within(
            &dir.path().join("locks/db-maintain.lock"),
            Duration::ZERO,
        )
        .unwrap();
        let error =
            vacuum_report_with(&db, false, temp_lock(&dir), HostRoom::default()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "another thegn is maintaining the state database; retry"
        );
        // Nothing was pruned while locked out.
        assert_eq!(db.entities_under("/gone/wt").unwrap().len(), 1);
        drop(holder);
        assert!(vacuum_report_with(&db, false, temp_lock(&dir), HostRoom::default()).is_ok());
        // A dry run never needs the lock.
        let _held = crate::db_maintain::maintenance_lock_at_within(
            &dir.path().join("locks/db-maintain.lock"),
            Duration::ZERO,
        )
        .unwrap();
        assert!(vacuum_report_with(&db, true, temp_lock(&dir), HostRoom::default()).is_ok());
    }

    #[test]
    fn vacuum_refuses_conversion_on_low_disk_and_reports_it_in_json() {
        let (dir, db) = legacy_fixture();
        let short = HostRoom {
            db_fs_free: Some(1),
            tmp_free: None,
        };
        let report = vacuum_report_with(&db, false, temp_lock(&dir), short).unwrap();
        assert_eq!(report.mode_after, AutoVacuum::None);
        let need = thegn_core::conversion_needs_bytes(&report.before);
        assert_eq!(
            report.refused,
            Some(Refusal {
                reason: "low_disk",
                need_bytes: need,
                free_bytes: 1,
            })
        );
        let encoded = serde_json::to_value(&report).unwrap();
        assert_eq!(encoded["refused"]["reason"], "low_disk");
        assert_eq!(encoded["refused"]["need_bytes"], need);
        assert_eq!(encoded["refused"]["free_bytes"], 1);
        assert_eq!(encoded["mode_after"], "none");

        // With room it converts and the field is absent.
        let report = vacuum_report_with(&db, false, temp_lock(&dir), HostRoom::default()).unwrap();
        assert_eq!(report.mode_after, AutoVacuum::Incremental);
        assert!(
            serde_json::to_value(&report)
                .unwrap()
                .get("refused")
                .is_none()
        );
    }

    #[test]
    fn manual_conversion_checks_room_above_the_auto_ceiling() {
        let big = DbSpace {
            page_size: 4096,
            page_count: 300 * 256,
            freelist_count: 0,
            auto_vacuum: AutoVacuum::None,
        };
        assert_eq!(conversion_shortfall(&big, HostRoom::default()), None);
        let short = HostRoom {
            db_fs_free: None,
            tmp_free: Some(MIB),
        };
        assert_eq!(
            conversion_shortfall(&big, short),
            Some((big.live_bytes(), MIB))
        );
    }

    #[test]
    fn plan_name_names_units_for_a_manual_conversion() {
        assert_eq!(
            plan_name(MaintenanceStep::TooLargeForAuto {
                live_bytes: 300 * MIB,
                free_bytes: 5 * MIB,
            }),
            "manual conversion (300 MiB live, 5 MiB reclaimable)"
        );
    }

    #[test]
    fn plan_name_covers_low_disk() {
        assert_eq!(
            plan_name(MaintenanceStep::LowDisk {
                need_bytes: 3 * MIB,
                free_bytes: MIB,
            }),
            "no conversion: needs 3 MB free, 1 MB available"
        );
    }

    /// Maintenance commands bypass the per-process integrity memo, so in-place
    /// page corruption is reported with the recovery guidance (THE-4144).
    #[test]
    fn tidy_and_vacuum_previews_report_in_place_corruption() {
        use std::io::{Seek, SeekFrom, Write};

        let _state = thegn_core::testenv::IsolatedState::new();
        let path = thegn_core::db::state_db_path();
        drop(Db::open_at(&path).unwrap());
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE corruption_probe (payload BLOB); \
             INSERT INTO corruption_probe VALUES (zeroblob(20000)); \
             PRAGMA wal_checkpoint(TRUNCATE); \
             PRAGMA journal_mode=DELETE;",
        )
        .unwrap();
        let page_size: i64 = conn
            .query_row("PRAGMA page_size", [], |row| row.get(0))
            .unwrap();
        let root_page: i64 = conn
            .query_row(
                "SELECT rootpage FROM sqlite_schema WHERE name = 'corruption_probe'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        drop(conn);
        let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.seek(SeekFrom::Start((page_size * (root_page - 1)) as u64))
            .unwrap();
        file.write_all(&[0; 100]).unwrap();
        drop(file);

        for action in [
            Action::Tidy {
                apply: false,
                json: true,
            },
            Action::Vacuum {
                dry_run: true,
                json: true,
            },
        ] {
            let error = format!("{:#}", run(action).unwrap_err());
            assert!(error.contains("corrupt"), "unexpected error: {error}");
            assert!(
                error.contains("upgrading-and-uninstalling.md"),
                "missing recovery guidance: {error}"
            );
        }
    }

    #[test]
    fn report_retention_uses_the_core_policy() {
        assert_eq!(NOTIFICATION_READ_RETENTION_SECS, 30 * 24 * 60 * 60);
    }
}
