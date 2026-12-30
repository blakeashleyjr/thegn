//! `thegn disk` / `thegn clean` — per-worktree disk-usage reporting and
//! reclaiming. `disk` scans and prints sizes (and refreshes the cache the live
//! UI reads); `clean` removes a worktree's regenerable `target/` while keeping
//! the checkout.

use anyhow::{Context, Result};
use serde::Serialize;
use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::store::{WorkspaceStore, WorktreeAuxStore};
use thegn_core::{disk, disk_reclaim, outln, worktree};

use super::{confirm, resolve_worktree};

/// Cargo's per-profile build lock, at `target/<profile>/.cargo-lock` (or one
/// level deeper under a cross-compilation triple). Its presence is not evidence
/// of anything; whether it can be locked is.
const CARGO_LOCK: &str = ".cargo-lock";

/// One lane directory under `<checkout>/target/lanes`, measured and explained.
#[derive(Debug, Clone, Serialize)]
struct LaneRow {
    /// Directory name under `target/lanes/`.
    lane: String,
    path: String,
    /// Apparent bytes of the whole lane directory.
    bytes: u64,
    /// The regenerable build output inside it ([`lane_build_bytes`]).
    build_bytes: u64,
    /// `checkout`, `build-dir` or `other` ([`LaneKind`]).
    kind: &'static str,
    /// The lane's own git checkout, when it has one. `None` means unverifiable,
    /// never a guess from the enclosing worktree.
    owner: Option<String>,
    branch: Option<String>,
    /// `building`, `active`, `idle` or `unknown` ([`lane_activity`]).
    activity: &'static str,
    activity_evidence: String,
    /// `eligible`, `held` or `unknown`.
    eligibility: &'static str,
    reason: String,
    /// The directory identity the row was measured from. `--apply` compares it
    /// again before removing anything; it is evidence, not a report field.
    #[serde(skip)]
    identity: Option<LaneIdentity>,
    /// Newest file mtime in the lane (`DiskUsage::newest_mtime`) at report
    /// time, so an apply pass can notice a write the size could not.
    #[serde(skip)]
    newest_mtime: u64,
}

/// A lane directory's identity at report time. `--apply` takes it again right
/// before removal so a lane replaced since the report (a rebuilt checkout, a
/// different branch) is never mistaken for the one that was measured.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LaneIdentity {
    canonical: std::path::PathBuf,
    len: u64,
    modified: Option<std::time::SystemTime>,
}

/// The `--json` document: one object, totals in the same unit as the rows.
#[derive(Debug, Clone, Serialize)]
struct LaneReport {
    root: String,
    unit: &'static str,
    scan_duration_ms: u64,
    total_bytes: u64,
    build_bytes: u64,
    /// Build output of lanes classified `eligible` only.
    eligible_bytes: u64,
    lanes: Vec<LaneRow>,
}

/// The `--apply` document: the dry-run report plus what the apply pass actually
/// removed and why everything else was left alone.
#[derive(Debug, Serialize)]
struct LaneApplyReport {
    report: LaneReport,
    /// Apparent bytes measured immediately before removal and confirmed gone.
    reclaimed_bytes: u64,
    removed: Vec<LaneRemoval>,
    skipped: Vec<LaneSkip>,
    apply_duration_ms: u64,
}

/// One lane whose build output was removed.
#[derive(Debug, Serialize)]
struct LaneRemoval {
    lane: String,
    /// What was actually removed: the lane's `target/` for a checkout copy, or
    /// the lane itself when the lane is a bare Cargo target dir.
    path: String,
    bytes: u64,
}

/// One lane left untouched, with the evidence that kept it. `eligibility` is the
/// report's class or, when the apply's own re-check kept a lane the report had
/// called eligible, the fresh class from that re-check (`held` or `unknown`).
/// A removal that failed part way is `retained`.
#[derive(Debug, Serialize)]
struct LaneSkip {
    lane: String,
    eligibility: String,
    reason: String,
}

/// What a lane directory is, from markers Cargo and git leave behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaneKind {
    /// A copy of the repository: regenerable output is its `target/`.
    Checkout,
    /// A bare Cargo target dir (`CARGO_TARGET_DIR` pointed straight at it).
    BuildDir,
    /// Logs, patches, notes; not a build lane.
    Other,
}

impl LaneKind {
    fn label(self) -> &'static str {
        match self {
            LaneKind::Checkout => "checkout",
            LaneKind::BuildDir => "build-dir",
            LaneKind::Other => "other",
        }
    }
}

/// `thegn wt disk --lanes [--worktree P] [--json] [--apply]` — inventory of the
/// build lanes beneath one checkout's `target/lanes/`, and (with `--apply`) the
/// explicit reclaim of the build output the inventory can still prove is idle.
///
/// A repository-hygiene audit (a private dated record) found 129 GiB in
/// `target/lanes/` with no way to say which lane was large, whose it was, or
/// whether it could be reclaimed. Each immediate subdirectory is measured with
/// the same parallel walk — and therefore the same apparent-byte accounting —
/// as a worktree scan (`disk::measure_tree`), then classified from evidence the
/// directory itself carries: its own git checkout, Cargo's build lock, and the
/// newest write anywhere in the tree.
///
/// The dry run deletes nothing. `--apply` re-checks each eligible candidate —
/// identity, kind, owner and branch, Cargo lock, newest write, and measured
/// bytes — immediately before removing only that lane's regenerable output, so
/// a lane that became active or changed hands is retained. No `worktree_disk`
/// cache row is touched, no other worktree is visited, and the walk runs on
/// this command's thread; it is never on the host event loop.
pub fn lanes(worktree_arg: Option<String>, json: bool, apply: bool) -> Result<()> {
    let started = std::time::Instant::now();
    let root = resolve_worktree(worktree_arg).join("target").join("lanes");
    let live_worktrees = Db::open()?
        .worktrees()?
        .into_iter()
        .map(|row| row.worktree)
        .collect::<std::collections::HashSet<_>>();
    let now = u64::try_from(thegn_core::util::now()).unwrap_or(0);
    let lanes = lane_report(&root, now, &live_worktrees)?;

    let total_bytes = lanes.iter().map(|lane| lane.bytes).sum();
    let build_bytes = lanes.iter().map(|lane| lane.build_bytes).sum();
    let eligible_bytes = lanes
        .iter()
        .filter(|lane| lane.eligibility == "eligible")
        .map(|lane| lane.build_bytes)
        .sum();
    let report = LaneReport {
        root: root.to_string_lossy().into_owned(),
        unit: "apparent file bytes",
        scan_duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        total_bytes,
        build_bytes,
        eligible_bytes,
        lanes,
    };

    if apply {
        return run_lane_apply(&root, &report, now, json);
    }

    if json {
        return super::emit_json(&report);
    }
    if report.lanes.is_empty() {
        outln!("No build lanes under {}.", terminal_line(&report.root));
        return Ok(());
    }
    outln!(
        "{:>10}  {:>10}  {:<9}  {:<11}  LANE",
        "BYTES",
        "BUILD",
        "ACTIVITY",
        "ELIGIBILITY"
    );
    for lane in &report.lanes {
        outln!("{}", lane_display_line(lane));
    }
    outln!(
        "{} lane(s): {} total, {} build output, {} eligible; scan {} ms (apparent file bytes)",
        report.lanes.len(),
        disk::human(report.total_bytes),
        disk::human(report.build_bytes),
        disk::human(report.eligible_bytes),
        report.scan_duration_ms
    );
    if report.eligible_bytes > 0 {
        outln!(
            "Dry run: `thegn wt disk --lanes --apply` reclaims the eligible build output after re-checking each lane."
        );
    }
    Ok(())
}

/// Measure and classify the immediate directories under `root`, largest first.
///
/// A missing `target/lanes/` is an empty inventory, not an error: most
/// checkouts never coordinate a build lane.
fn lane_report(
    root: &std::path::Path,
    now: u64,
    live_worktrees: &std::collections::HashSet<String>,
) -> Result<Vec<LaneRow>> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut lanes = Vec::new();
    for entry in entries {
        let entry = entry?;
        // Only real directories directly under the root: a symlinked lane could
        // point anywhere, and the walk would count nothing anyway.
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            lanes.push(LaneRow {
                lane: entry.file_name().to_string_lossy().into_owned(),
                path: entry.path().to_string_lossy().into_owned(),
                bytes: 0,
                build_bytes: 0,
                kind: LaneKind::Other.label(),
                owner: None,
                branch: None,
                activity: "unknown",
                activity_evidence: "symlink, not followed".to_string(),
                eligibility: "unknown",
                reason: "symlink, not followed; contents are not inspected".to_string(),
                identity: None,
                newest_mtime: 0,
            });
            continue;
        }
        if !file_type.is_dir() {
            continue;
        }

        let path = entry.path();
        let usage = disk::measure_tree(&path);
        let kind = lane_kind(&path);
        let (owner, branch) = lane_checkout(&path);
        let (activity, activity_evidence) = lane_activity(&path, kind, usage.newest_mtime, now);
        let bare = bare_owner_proof(&path, kind, now, live_worktrees);

        let (eligibility, reason) = lane_verdict(
            kind,
            owner.as_deref(),
            bare.as_ref(),
            activity,
            &activity_evidence,
            usage.newest_mtime,
            now,
        );

        lanes.push(LaneRow {
            lane: entry.file_name().to_string_lossy().into_owned(),
            path: path.to_string_lossy().into_owned(),
            bytes: usage.total_bytes,
            build_bytes: lane_build_bytes(kind, &usage),
            kind: kind.label(),
            owner,
            branch,
            activity,
            activity_evidence,
            eligibility,
            reason,
            identity: lane_identity(&path).ok(),
            newest_mtime: usage.newest_mtime,
        });
    }
    lanes.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.lane.cmp(&b.lane)));
    Ok(lanes)
}

/// The regenerable output inside a lane: the `target/` subtree of a checkout
/// copy, or the whole directory when the lane is itself a Cargo target dir.
/// Apparent bytes either way, so a lane and a worktree are the same unit.
fn lane_build_bytes(kind: LaneKind, usage: &disk::DiskUsage) -> u64 {
    match kind {
        LaneKind::Checkout => usage.target_bytes,
        LaneKind::BuildDir => usage.total_bytes,
        LaneKind::Other => 0,
    }
}

/// Eligibility and its reason from measured evidence alone, shared by the dry
/// run and the apply pass so the two can never disagree about what is eligible.
fn lane_verdict(
    kind: LaneKind,
    owner: Option<&str>,
    bare: Option<&Result<String, String>>,
    activity: &str,
    activity_evidence: &str,
    newest_mtime: u64,
    now: u64,
) -> (&'static str, String) {
    if kind == LaneKind::Other {
        (
            "unknown",
            "not a build lane: no target/, Cargo.toml or Cargo target marker".to_string(),
        )
    } else if activity == "building" {
        (
            "held",
            format!("{activity_evidence}; a build may still own these artifacts"),
        )
    } else if activity == "active" {
        (
            "held",
            format!("{activity_evidence}; a build may be running"),
        )
    } else if kind == LaneKind::BuildDir {
        // A bare target dir is reclaimed whole only on a proof from its owner
        // marker (`bare_owner_proof`); anything less stays unknown.
        match bare {
            Some(Ok(proof)) if activity == "idle" => {
                let idle_secs = now.saturating_sub(newest_mtime);
                (
                    "eligible",
                    format!(
                        "{proof}; nothing written for {} and no build lock held",
                        human_age(idle_secs)
                    ),
                )
            }
            Some(Err(reason)) => ("unknown", reason.clone()),
            _ => (
                "unknown",
                "bare target dir: no activity evidence; retained".to_string(),
            ),
        }
    } else if owner.is_none() {
        (
            "unknown",
            "no git checkout to attribute the lane to; ownership unknown".to_string(),
        )
    } else if activity == "idle" {
        let idle_secs = now.saturating_sub(newest_mtime);
        (
            "eligible",
            format!(
                "verified checkout; nothing written for {} and no build lock held",
                human_age(idle_secs)
            ),
        )
    } else {
        ("unknown", "no activity evidence; retained".to_string())
    }
}

/// Stat a lane directory so `--apply` can tell it apart from a directory that
/// replaced it after the report. A symlinked lane is refused: the inventory
/// never follows one and neither does removal.
fn lane_identity(lane: &std::path::Path) -> Result<LaneIdentity> {
    let metadata = std::fs::symlink_metadata(lane)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        anyhow::bail!("not a regular directory");
    }
    Ok(LaneIdentity {
        canonical: lane.canonicalize()?,
        len: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

/// What `--apply` removes for a lane. A checkout copy gives up only its `target/`
/// subtree, keeping its `.git`, `Cargo.toml` and sources. A bare Cargo target
/// dir is removed whole, and only when `bare_proven` says its owner marker
/// proves it is orphaned (`bare_owner_proof`). Without that proof it is never
/// a removal target.
fn lane_reclaim_target(
    kind: LaneKind,
    lane: &std::path::Path,
    bare_proven: bool,
) -> Option<std::path::PathBuf> {
    match kind {
        LaneKind::Checkout => Some(lane.join("target")),
        LaneKind::BuildDir if bare_proven => Some(lane.to_path_buf()),
        LaneKind::BuildDir | LaneKind::Other => None,
    }
}

/// Ownership proof for a bare Cargo target lane, from its owner marker and the
/// lane's contents. `None` for every other kind of lane.
fn bare_owner_proof(
    lane: &std::path::Path,
    kind: LaneKind,
    now: u64,
    live_worktrees: &std::collections::HashSet<String>,
) -> Option<Result<String, String>> {
    (kind == LaneKind::BuildDir).then(|| prove_bare_owner(lane, now, live_worktrees))
}

/// Prove a bare target lane is orphaned: its marker names a creator that no
/// longer exists, the marker shows no recent use, and the lane holds no
/// checkout or source files. Any doubt is an `Err` naming why.
fn prove_bare_owner(
    lane: &std::path::Path,
    now: u64,
    live_worktrees: &std::collections::HashSet<String>,
) -> Result<String, String> {
    let owner = match disk::read_lane_owner(lane) {
        Ok(Some(owner)) => owner,
        Ok(None) => {
            return Err("bare target dir: no owner marker; never removed whole".to_string());
        }
        Err(error) => {
            return Err(format!(
                "bare target dir: owner marker unreadable ({error}); never removed whole"
            ));
        }
    };
    if owner.creator_path.is_empty() {
        return Err("owner marker names no creator path; retained".to_string());
    }
    if owner.worktree_id.trim().is_empty() {
        return Err("owner marker names no worktree id; retained".to_string());
    }
    if owner.worktree_id != owner.creator_path {
        return Err("owner marker worktree id does not match its creator path; retained".into());
    }
    let creator = std::path::Path::new(&owner.creator_path);
    if !creator.is_absolute() {
        return Err(format!(
            "owner {} is not an absolute path; retained",
            owner.creator_path
        ));
    }
    // A creator whose parent is also missing may sit on an unmounted volume or
    // a vanished remote root, which proves nothing about the creator itself.
    if !creator.parent().is_some_and(|parent| parent.exists()) {
        return Err(format!(
            "owner {} has no existing parent directory; retained",
            owner.creator_path
        ));
    }
    if !live_worktrees.contains(&owner.worktree_id) {
        return Err(format!(
            "owner marker worktree {} is not registered; retained",
            owner.worktree_id
        ));
    }
    match std::fs::symlink_metadata(creator) {
        Ok(_) => {
            return Err(format!(
                "owner {} still exists; retained",
                owner.creator_path
            ));
        }
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(format!(
                "owner {} is unverifiable: {error}; retained",
                owner.creator_path
            ));
        }
        Err(_) => {}
    }
    if lane_holds_sources(lane) {
        return Err("bare target dir holds .git or source files; never removed whole".to_string());
    }
    let used_secs = now.saturating_sub(owner.last_used_at);
    if used_secs <= disk_reclaim::LOW_DISK_MIN_IDLE_SECS {
        return Err(format!(
            "owner marker shows use {} ago; retained",
            human_age(used_secs)
        ));
    }
    Ok(format!(
        "owner {} (worktree {}) is gone",
        owner.creator_path, owner.worktree_id
    ))
}

/// Whether a bare target dir's top level holds anything a checkout or source
/// tree would: `.git`, `Cargo.toml`, `src/` or a `.rs` file. An unreadable
/// directory counts as holding them, so the lane is kept.
fn lane_holds_sources(lane: &std::path::Path) -> bool {
    let Ok(entries) = std::fs::read_dir(lane) else {
        return true;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return true;
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == ".git" || name == "Cargo.toml" || name == "src" || name.ends_with(".rs") {
            return true;
        }
    }
    false
}

/// Re-prove one reported lane immediately before removing its build output.
///
/// Returns the directory to remove and the apparent bytes in it, or the fresh
/// eligibility class (`held` or `unknown`) and the reason the lane must be left
/// alone. Everything is read again here rather than
/// trusted from the report, so a lane that became active, changed hands, or
/// changed shape between the dry run and the apply is retained.
fn verified_reclaim_target(
    row: &LaneRow,
    root: &std::path::Path,
    now: u64,
    live_worktrees: &std::collections::HashSet<String>,
) -> std::result::Result<(std::path::PathBuf, u64, Vec<std::fs::File>), (&'static str, String)> {
    // Changed or ambiguous evidence is `unknown`; a lane that may be building
    // is `held`, matching the classes the dry run uses.
    let unknown = |reason: String| ("unknown", reason);
    let lane = std::path::Path::new(&row.path);
    if lane.parent() != Some(root) {
        return Err(unknown(
            "lane is no longer a direct child of this target/lanes".into(),
        ));
    }
    let kind = lane_kind(lane);
    let usage = disk::measure_tree(lane);
    let (activity, evidence) = lane_activity(lane, kind, usage.newest_mtime, now);
    if activity == "building" || activity == "active" {
        return Err(("held", format!("{evidence}; a build may be running")));
    }
    if usage.newest_mtime > row.newest_mtime {
        return Err(("held", "lane was written after the report".into()));
    }
    let identity =
        lane_identity(lane).map_err(|error| unknown(format!("lane is unreadable: {error}")))?;
    let Some(reported) = row.identity.as_ref() else {
        return Err(unknown(
            "lane identity was unavailable at report time".into(),
        ));
    };
    if reported != &identity {
        return Err(unknown(
            "lane directory identity changed after the report".into(),
        ));
    }
    if kind.label() != row.kind {
        return Err(unknown(format!(
            "lane kind changed after the report ({} -> {})",
            row.kind,
            kind.label()
        )));
    }
    let (owner, branch) = lane_checkout(lane);
    if owner != row.owner || branch != row.branch {
        return Err(unknown("lane ownership changed after the report".into()));
    }
    // The activity probe runs before identity/content checks so positive
    // activity wins over ambiguous changes. Locks acquired below close the race
    // with a build starting after that probe.
    let bare = bare_owner_proof(lane, kind, now, live_worktrees);
    let (eligibility, reason) = lane_verdict(
        kind,
        owner.as_deref(),
        bare.as_ref(),
        activity,
        &evidence,
        usage.newest_mtime,
        now,
    );
    if eligibility != "eligible" {
        return Err((eligibility, format!("lane is now {eligibility}: {reason}")));
    }
    let bare_proven = matches!(bare, Some(Ok(_)));
    let Some(target) = lane_reclaim_target(kind, lane, bare_proven) else {
        return Err(unknown(
            "not a build lane: no build output to reclaim".into(),
        ));
    };
    let build_bytes = lane_build_bytes(kind, &usage);
    if usage.total_bytes != row.bytes || build_bytes != row.build_bytes {
        return Err(unknown("lane contents changed after the report".into()));
    }
    if usage.newest_mtime < row.newest_mtime {
        return Err(unknown(
            "newest artifact changed after the report without evidence of a write".into(),
        ));
    }
    // Hold every Cargo lock across the removal, so a build that starts now
    // blocks on the lock instead of building into a half-deleted tree.
    let guards = lock_all_cargo_locks(&target).map_err(|reason| ("held", reason))?;
    Ok((target, build_bytes, guards))
}

/// Remove the build output of every reported lane that still proves it is the
/// same, inactive, unlocked, owned lane, one candidate at a time.
///
/// The plan is the dry-run report, and nothing here trusts it: each candidate
/// is re-measured and re-probed immediately before its output is removed, and
/// any change keeps the lane. Removal is per lane, so a partial pass is
/// retryable — the lanes it could not remove stay eligible for a later apply.
fn apply_lane_plan(
    root: &std::path::Path,
    report: &LaneReport,
    now: u64,
    live_worktrees: &std::collections::HashSet<String>,
) -> LaneApplyReport {
    let started = std::time::Instant::now();
    let mut reclaimed_bytes = 0u64;
    let mut removed: Vec<LaneRemoval> = Vec::new();
    // Accounting is keyed by the row's index in the report, never by its
    // display name: two non-UTF-8 lane names can share one lossy spelling.
    let mut removed_rows: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
    let mut skip_details: std::collections::BTreeMap<usize, LaneSkip> =
        std::collections::BTreeMap::new();

    for (index, row) in report.lanes.iter().enumerate() {
        if row.eligibility != "eligible" {
            continue; // reported held/unknown: never a candidate
        }
        if row.build_bytes == 0 {
            skip_details.insert(
                index,
                LaneSkip {
                    lane: row.lane.clone(),
                    eligibility: row.eligibility.to_string(),
                    reason: "no build output to reclaim".to_string(),
                },
            );
            continue;
        }
        let (target, bytes, guards) = match verified_reclaim_target(row, root, now, live_worktrees)
        {
            Ok(verified) => verified,
            Err((eligibility, reason)) => {
                skip_details.insert(
                    index,
                    LaneSkip {
                        lane: row.lane.clone(),
                        // The lane was eligible at report time but the apply's
                        // own re-check kept it: report the fresh class.
                        eligibility: eligibility.to_string(),
                        reason,
                    },
                );
                continue;
            }
        };
        let outcome = std::fs::remove_dir_all(&target);
        drop(guards);
        match outcome {
            Ok(()) => {
                reclaimed_bytes = reclaimed_bytes.saturating_add(bytes);
                removed_rows.insert(index);
                removed.push(LaneRemoval {
                    lane: row.lane.clone(),
                    path: target.to_string_lossy().into_owned(),
                    bytes,
                });
            }
            Err(error) => {
                // A partial removal still freed bytes; measure what is left so
                // the report states what was actually reclaimed, and leave the
                // lane for a retry.
                let remaining = disk::measure_tree(&target).total_bytes;
                let reclaimed = bytes.saturating_sub(remaining);
                reclaimed_bytes = reclaimed_bytes.saturating_add(reclaimed);
                skip_details.insert(
                    index,
                    LaneSkip {
                        lane: row.lane.clone(),
                        eligibility: "retained".to_string(),
                        reason: format!(
                            "removal failed after reclaiming {} apparent bytes: {error}",
                            disk::human(reclaimed)
                        ),
                    },
                );
            }
        }
    }

    // Every lane not removed is accounted for, including the ones the dry run
    // already reported as held or unknown.
    let mut skipped: Vec<LaneSkip> = Vec::new();
    for (index, row) in report.lanes.iter().enumerate() {
        if removed_rows.contains(&index) {
            continue;
        }
        if let Some(detail) = skip_details.remove(&index) {
            skipped.push(detail);
        } else {
            skipped.push(LaneSkip {
                lane: row.lane.clone(),
                eligibility: row.eligibility.to_string(),
                reason: row.reason.clone(),
            });
        }
    }
    skipped.sort_by(|a, b| a.lane.cmp(&b.lane));

    LaneApplyReport {
        report: report.clone(),
        reclaimed_bytes,
        removed,
        skipped,
        apply_duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    }
}

/// Run the plan and print (or emit) the apply report.
fn run_lane_apply(root: &std::path::Path, report: &LaneReport, now: u64, json: bool) -> Result<()> {
    let live_worktrees = Db::open()
        .context("open the worktree store to verify bare-lane owners")?
        .worktrees()
        .context("read the worktree store to verify bare-lane owners")?
        .into_iter()
        .map(|row| row.worktree)
        .collect::<std::collections::HashSet<_>>();
    let applied = apply_lane_plan(root, report, now, &live_worktrees);
    let failed = applied
        .skipped
        .iter()
        .filter(|skipped| skipped.reason.starts_with("removal failed"))
        .count();
    if json {
        super::emit_json(&applied)?;
        if failed > 0 {
            anyhow::bail!("{failed} lane(s) could not be fully removed");
        }
        return Ok(());
    }
    if report.lanes.is_empty() {
        outln!("No build lanes under {}.", terminal_line(&report.root));
        return Ok(());
    }
    outln!("Build lane cleanup in {}", terminal_line(&report.root));
    for removal in &applied.removed {
        outln!("{}", removed_display_line(removal));
    }
    for skipped in &applied.skipped {
        outln!("{}", skipped_display_line(skipped));
    }
    outln!(
        "Reclaimed {} apparent bytes across {} lane(s); {} lane(s) left untouched; apply {} ms.",
        disk::human(applied.reclaimed_bytes),
        applied.removed.len(),
        applied.skipped.len(),
        applied.apply_duration_ms
    );
    outln!(
        "Only regenerable build output was removed; checkout sources, .git and Cargo.toml are kept. Bare target lanes are removed whole only with a verified owner marker; others are never removed. Cleanup is opt-in: do not pass --apply to stop it."
    );
    if failed > 0 {
        anyhow::bail!("{failed} lane(s) could not be fully removed");
    }
    Ok(())
}

/// Classify a lane from markers Cargo leaves on disk. `target/` or `Cargo.toml`
/// makes it a checkout copy; a target dir pointed at directly has Cargo's own
/// `.rustc_info.json` (or a profile directory) at its root.
fn lane_kind(lane: &std::path::Path) -> LaneKind {
    if real_dir(&lane.join("target")) || real_file(&lane.join("Cargo.toml")) {
        LaneKind::Checkout
    } else if real_file(&lane.join(".rustc_info.json")) || real_dir(&lane.join("debug")) {
        LaneKind::BuildDir
    } else {
        LaneKind::Other
    }
}

/// `symlink_metadata` predicates: a symlinked `target/` must not be mistaken for
/// build output, because the size walk does not follow it.
fn real_dir(path: &std::path::Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

fn real_file(path: &std::path::Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
}

/// The checkout that owns a lane, plus its branch, read from the lane's own
/// `.git` — a directory for a clone, a `gitdir:` file for a linked worktree.
///
/// A plain scratch directory inside the enclosing checkout has no checkout of
/// its own, so its owner stays unknown instead of being attributed to the
/// worktree that happens to contain it: ownership has to be verifiable, because
/// it is what makes a lane reclaimable.
fn lane_checkout(lane: &std::path::Path) -> (Option<String>, Option<String>) {
    let Some(git_dir) = lane_git_dir(lane) else {
        return (None, None);
    };
    // A `.git` entry alone proves nothing: a pruned linked worktree leaves a
    // `gitdir:` file pointing nowhere. Ownership needs a git dir that resolves
    // and a readable `HEAD`.
    if !real_file(&git_dir.join("HEAD")) || std::fs::read_to_string(git_dir.join("HEAD")).is_err() {
        return (None, None);
    }
    (
        Some(lane.to_string_lossy().into_owned()),
        head_branch(&git_dir),
    )
}

/// The lane's git dir: `.git` as a directory (a clone), or the path in a
/// `gitdir: <path>` file (a linked worktree), resolved against the lane.
fn lane_git_dir(lane: &std::path::Path) -> Option<std::path::PathBuf> {
    let dot_git = lane.join(".git");
    let meta = std::fs::symlink_metadata(&dot_git).ok()?;
    if meta.is_dir() {
        return Some(dot_git);
    }
    if !meta.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let target = text.trim().strip_prefix("gitdir:")?.trim();
    if target.is_empty() {
        return None;
    }
    let path = std::path::Path::new(target);
    Some(if path.is_absolute() {
        path.to_path_buf()
    } else {
        lane.join(path)
    })
}

/// Branch from a checkout's `HEAD`. A detached HEAD has no branch name, which
/// is reported as such rather than guessed from a ref that may not exist.
fn head_branch(git_dir: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    text.trim()
        .strip_prefix("ref: refs/heads/")
        .map(str::to_string)
}

/// What the filesystem says about a lane's activity.
///
/// A held Cargo lock wins over mtime: a long single-crate compile can go quiet
/// for longer than the recency window while the build is very much alive. The
/// lock is only `try_lock`ed — acquiring it proves nothing is building, and the
/// handle is dropped immediately so the probe can never block or disturb a
/// build.
fn lane_activity(
    lane: &std::path::Path,
    kind: LaneKind,
    newest_mtime: u64,
    now: u64,
) -> (&'static str, String) {
    if kind == LaneKind::Other {
        return (
            "unknown",
            "not a build lane: no build output to inspect".to_string(),
        );
    }
    if let Some(lock) = held_cargo_lock(&lane_target(lane, kind)) {
        let shown = lock.strip_prefix(lane).unwrap_or(&lock);
        return (
            "building",
            format!("cargo build lock held at {}", shown.display()),
        );
    }
    if newest_mtime == 0 {
        return ("unknown", "no readable file mtime".to_string());
    }
    let idle_secs = now.saturating_sub(newest_mtime);
    let status = if idle_secs <= disk_reclaim::LOW_DISK_MIN_IDLE_SECS {
        "active"
    } else {
        "idle"
    };
    (status, format!("newest write {} ago", human_age(idle_secs)))
}

/// Where a lane keeps Cargo's profiles: its `target/` subtree for a checkout
/// copy, or the lane itself when the lane is a bare target dir.
fn lane_target(lane: &std::path::Path, kind: LaneKind) -> std::path::PathBuf {
    match kind {
        LaneKind::BuildDir => lane.to_path_buf(),
        _ => lane.join("target"),
    }
}

/// Every Cargo build lock file under a target dir.
///
/// Cargo puts the lock at `target/<profile>/.cargo-lock`, and for a cross
/// compilation at `target/<triple>/<profile>/.cargo-lock`. Only those two shapes
/// are probed — a full second traversal of a 100 GiB target tree to find a lock
/// would double the cost of the report.
fn cargo_lock_candidates(target: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut candidates = Vec::new();
    let Ok(profiles) = std::fs::read_dir(target) else {
        return candidates;
    };
    for profile in profiles.flatten() {
        let Ok(file_type) = profile.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let dir = profile.path();
        let direct = dir.join(CARGO_LOCK);
        if real_file(&direct) {
            candidates.push(direct);
            continue;
        }
        // Not a profile dir with a lock, so it may be a target triple; look one
        // level down for the profile's lock.
        let Ok(inner) = std::fs::read_dir(&dir) else {
            continue;
        };
        for profile in inner.flatten() {
            let Ok(file_type) = profile.file_type() else {
                continue;
            };
            if !file_type.is_dir() {
                continue;
            }
            let nested = profile.path().join(CARGO_LOCK);
            if real_file(&nested) {
                candidates.push(nested);
            }
        }
    }
    candidates.sort();
    candidates
}

/// The first Cargo build lock a live build holds, if any.
fn held_cargo_lock(target: &std::path::Path) -> Option<std::path::PathBuf> {
    cargo_lock_candidates(target)
        .into_iter()
        .find(|path| lock_is_held(path))
}

/// Take every Cargo lock under `target` exclusively and return the open
/// handles; dropping them releases the locks. A lock that cannot be opened or
/// taken means a build may be live, so the lane is retained.
fn lock_all_cargo_locks(
    target: &std::path::Path,
) -> std::result::Result<Vec<std::fs::File>, String> {
    let mut guards = Vec::new();
    for path in cargo_lock_candidates(target) {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|error| format!("cargo lock {} unavailable: {error}", path.display()))?;
        if file.try_lock().is_err() {
            return Err(format!("cargo build lock held at {}", path.display()));
        }
        guards.push(file);
    }
    Ok(guards)
}

/// Whether another process (or another open handle) holds `path`'s lock. A lock
/// file that cannot be opened counts as held: the conservative answer keeps a
/// lane out of the eligible set rather than guessing.
fn lock_is_held(path: &std::path::Path) -> bool {
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    else {
        return true;
    };
    let held = file.try_lock().is_err();
    // The probe's lock (if any) is released here, before the report is printed.
    drop(file);
    held
}

/// Compact age for the report: `12s`, `9m`, `3h`, `5d`.
fn human_age(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3_600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

/// How a lane is identified in the text table: directory name plus the branch
/// of its own checkout, or why there is no owner to name.
fn lane_label(lane: &LaneRow) -> String {
    match &lane.branch {
        Some(branch) => format!("{} ({branch})", lane.lane),
        None if lane.owner.is_some() => format!("{} (detached)", lane.lane),
        None => format!("{} (owner unknown)", lane.lane),
    }
}

/// Neutralize terminal controls in one human-readable output line. Lane names,
/// branches, owner paths and parser errors all come from directories or marker
/// files a sandbox can write; the JSON form escapes controls itself and keeps
/// the exact identities the filesystem and registry checks use.
fn terminal_line(line: &str) -> String {
    thegn_core::terminal_text::display_text(line).into_owned()
}

/// Render one lane row for the terminal.
fn lane_display_line(lane: &LaneRow) -> String {
    terminal_line(&format!(
        "{:>10}  {:>10}  {:<9}  {:<11}  {} — {}",
        disk::human(lane.bytes),
        disk::human(lane.build_bytes),
        lane.activity,
        lane.eligibility,
        lane_label(lane),
        lane.reason
    ))
}

/// Render one `--apply` removal line for the terminal.
fn removed_display_line(removal: &LaneRemoval) -> String {
    terminal_line(&format!(
        "reclaimed {}  {} — {}",
        disk::human(removal.bytes),
        removal.lane,
        removal.path
    ))
}

/// Render one `--apply` skip line for the terminal.
fn skipped_display_line(skipped: &LaneSkip) -> String {
    terminal_line(&format!("skipped   {} — {}", skipped.lane, skipped.reason))
}

/// `thegn disk [--worktree P] [--all]` — measure and print worktree sizes,
/// largest first, with a grand total and a threshold note. Also refreshes the
/// `worktree_disk` cache so a running host paints fresh sizes immediately.
pub fn disk(cfg: &Config, worktree_arg: Option<String>, all: bool, json: bool) -> Result<()> {
    let db = Db::open()?;

    // Target set: every known worktree (default / --all), or just the resolved one.
    let targets: Vec<(std::path::PathBuf, Option<String>, String)> =
        if all || worktree_arg.is_none() {
            db.worktrees()?
                .into_iter()
                .map(|w| {
                    let key = w.worktree;
                    (std::path::PathBuf::from(&key), Some(key), w.branch)
                })
                .collect()
        } else {
            // best-effort: an unreadable store only loses the branch label.
            let known = db.worktrees().unwrap_or_default();
            let path = resolve_worktree(worktree_arg);
            let key = known_worktree_key(&path, known.iter().map(|w| w.worktree.as_str()));
            let branch = known
                .into_iter()
                .find(|w| Some(w.worktree.as_str()) == key.as_deref())
                .map(|w| w.branch)
                .unwrap_or_default();
            vec![(path, key, branch)]
        };

    // This command walks local directories, so a worktree that lives on another
    // machine is left out rather than reported with its local checkout's size.
    // best-effort: `worktrees()` already succeeded or was tolerated above.
    let locations =
        thegn_core::remote::WorktreeLocations::from_rows(&db.worktrees().unwrap_or_default());
    let (remote, targets): (Vec<_>, Vec<_>) = targets.into_iter().partition(|(path, key, _)| {
        let registered = key.as_deref().map_or(path.as_path(), std::path::Path::new);
        locations.loc(registered).is_remote()
    });

    let mut rows: Vec<(String, String, disk::DiskUsage)> = targets
        .into_iter()
        .filter_map(|(path, key, branch)| {
            if !path.is_dir() {
                return None;
            }
            let usage = disk::measure_worktree(&path);
            // Refresh the cache the UI reads.
            // best-effort: cache write: the DB is a cache; git/forge stays the source of truth
            if let Some(key) = key {
                let _ =
                    db.put_worktree_disk(&key, usage.total_bytes as i64, usage.target_bytes as i64);
            }
            Some((path.to_string_lossy().into_owned(), branch, usage))
        })
        .collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.2.total_bytes));

    let skipped = (!remote.is_empty()).then(|| {
        format!(
            "{} remote worktree(s) not measured: this command sizes local checkouts only.",
            remote.len()
        )
    });
    if json {
        // stderr, so the JSON on stdout keeps its shape.
        if let Some(note) = &skipped {
            thegn_core::msg::write_stderr_line(note);
        }
        #[derive(serde::Serialize)]
        struct DiskJson<'a> {
            worktree: &'a str,
            branch: &'a str,
            total_bytes: u64,
            target_bytes: u64,
        }
        let out: Vec<DiskJson> = rows
            .iter()
            .map(|(path, branch, u)| DiskJson {
                worktree: path,
                branch,
                total_bytes: u.total_bytes,
                target_bytes: u.target_bytes,
            })
            .collect();
        return super::emit_json(&out);
    }

    if let Some(note) = &skipped {
        outln!("{note}");
    }
    if rows.is_empty() {
        outln!("No worktrees found.");
        return Ok(());
    }

    outln!("{:>9}  {:>9}  {}", "SIZE", "TARGET", "WORKTREE");
    let mut grand = 0u64;
    let mut grand_target = 0u64;
    for (path, branch, u) in &rows {
        grand += u.total_bytes;
        grand_target += u.target_bytes;
        let label = if branch.is_empty() {
            path.clone()
        } else {
            format!("{branch}  {path}")
        };
        outln!(
            "{:>9}  {:>9}  {}",
            disk::human(u.total_bytes),
            disk::human(u.target_bytes),
            label
        );
    }
    outln!(
        "{:>9}  {:>9}  {} worktree(s)",
        disk::human(grand),
        disk::human(grand_target),
        rows.len()
    );
    outln!(
        "Reclaimable (target/): {} — `thegn wt clean --all` to recover.",
        disk::human(grand_target)
    );

    let threshold = cfg.disk.warn_threshold_gb;
    if exceeds_warn_threshold(grand, threshold) {
        outln!(
            "⚠ Total {} exceeds the {}G warning threshold ([disk].warn_threshold_gb).",
            disk::human(grand),
            threshold
        );
    }
    Ok(())
}

/// `thegn clean [--worktree P] [--all] [--force]` — reclaim `target/` for the
/// resolved worktree (default), or every worktree (`--all`). Refuses the active
/// worktree (`$THEGN_WORKTREE`); `cargo clean` takes the build lock so a
/// concurrent build serializes rather than corrupts. Prompts unless `--force`.
pub fn clean(cfg: &Config, worktree_arg: Option<String>, all: bool, force: bool) -> Result<()> {
    let db = Db::open()?;
    let active = std::env::var_os("THEGN_WORKTREE").map(std::path::PathBuf::from);

    let targets: Vec<(std::path::PathBuf, Option<String>)> = if all {
        db.worktrees()?
            .into_iter()
            .map(|w| {
                let key = w.worktree;
                (std::path::PathBuf::from(&key), Some(key))
            })
            .collect()
    } else {
        // best-effort: an unknown store row still cleans the canonical path.
        let known = db.worktrees().unwrap_or_default();
        let path = resolve_worktree(worktree_arg);
        let key = known_worktree_key(&path, known.iter().map(|w| w.worktree.as_str()));
        vec![(path, key)]
    };

    let mut total_reclaimed = 0u64;
    let mut cleaned = 0u32;
    let mut failed = 0u32;
    for (path, key) in targets {
        if !path.is_dir() {
            continue;
        }
        if is_active_worktree(&path, active.as_deref().map(std::path::Path::as_os_str)) {
            outln!("skip (active worktree): {}", path.display());
            continue;
        }
        let target = path.join("target");
        if !target.is_dir() {
            continue;
        }
        // The size only feeds the prompt; `--force` shows none, and
        // `clean_target` measures what it reclaims itself.
        if let Some(size) = prompt_size(force, || disk::measure_worktree(&path).target_bytes)
            && !confirm(&format!(
                "Remove {} of build artifacts in {}?",
                disk::human(size),
                path.display()
            ))
        {
            outln!("skip: {}", path.display());
            continue;
        }
        match worktree::clean_target(&path) {
            Ok(reclaimed) => {
                if let Some(key) = key {
                    let _ = db.delete_worktree_disk(&key); // best-effort cache invalidation
                }
                total_reclaimed += reclaimed;
                cleaned += 1;
                outln!("cleaned {} from {}", disk::human(reclaimed), path.display());
            }
            Err(e) => {
                outln!("failed to clean {}: {e}", path.display());
                failed += 1;
            }
        }
    }
    // `cfg` is read for symmetry with `disk` (future per-repo policy); silence
    // the unused warning without changing the signature.
    let _ = cfg;
    outln!(
        "Reclaimed {} across {cleaned} worktree(s).",
        disk::human(total_reclaimed)
    );
    // Exit code matters for scripting/CI: a partial failure (one or more targets
    // failed to clean) must be non-zero so callers can detect it. A fully
    // successful run — including one that cleaned nothing — stays Ok(()).
    if failed > 0 {
        anyhow::bail!("{failed} worktree(s) failed to clean");
    }
    Ok(())
}

/// The size shown in `clean`'s confirmation prompt, or `None` under `--force`,
/// where no prompt is shown. `measure` walks the whole worktree, so it must not
/// run for a number nobody reads.
fn prompt_size(force: bool, measure: impl FnOnce() -> u64) -> Option<u64> {
    (!force).then(measure)
}

/// Whether `[disk].warn_threshold_gb` (`0` = off) is exceeded by `total` bytes.
/// Saturates so an absurdly large threshold never overflows.
fn exceeds_warn_threshold(total: u64, threshold_gb: u64) -> bool {
    threshold_gb > 0 && total > threshold_gb.saturating_mul(1024 * 1024 * 1024)
}

/// A path compared by identity: canonical when it resolves, as given otherwise.
fn canonical_path(path: &std::path::Path) -> std::path::PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// The key an explicit `--worktree` path is stored under. `--worktree .`,
/// a trailing slash or a symlinked spelling all name the store's own row, so the
/// cache row written (or cleared) is the one the UI reads. An unknown worktree
/// keys by its canonical path rather than by whatever the user typed.
fn known_worktree_key<'a>(
    path: &std::path::Path,
    known: impl IntoIterator<Item = &'a str>,
) -> Option<String> {
    let known: Vec<&str> = known.into_iter().collect();
    if let Some(exact) = path
        .to_str()
        .and_then(|path| known.iter().find(|row| **row == path))
    {
        return Some((*exact).to_string());
    }
    let canonical = canonical_path(path);
    known
        .iter()
        .find(|row| canonical_path(std::path::Path::new(row)) == canonical)
        .map(|row| (*row).to_string())
        .or_else(|| canonical.to_str().map(str::to_string))
}

/// Whether `path` is the active worktree named by `$THEGN_WORKTREE`, by
/// filesystem identity rather than string spelling.
fn is_active_worktree(path: &std::path::Path, active: Option<&std::ffi::OsStr>) -> bool {
    active
        .is_some_and(|active| canonical_path(path) == canonical_path(std::path::Path::new(active)))
}

#[cfg(test)]
mod path_tests {
    use super::*;

    #[test]
    fn warn_threshold_does_not_overflow_on_a_huge_setting() {
        // 20 billion GiB overflows `u64` when multiplied out unchecked.
        assert!(!exceeds_warn_threshold(u64::MAX - 1, 20_000_000_000));
        assert!(exceeds_warn_threshold(2 * 1024 * 1024 * 1024 + 1, 2));
        assert!(
            !exceeds_warn_threshold(u64::MAX, 0),
            "0 disables the warning"
        );
    }

    #[test]
    fn forced_clean_does_not_measure_for_a_prompt_it_never_shows() {
        let mut walks = 0;
        assert_eq!(
            prompt_size(true, || {
                walks += 1;
                7
            }),
            None
        );
        assert_eq!(walks, 0, "--force must not walk the worktree for a size");
        assert_eq!(
            prompt_size(false, || {
                walks += 1;
                7
            }),
            Some(7)
        );
        assert_eq!(walks, 1, "the prompt still shows a measured size");
    }

    #[test]
    fn active_worktree_matches_any_spelling_of_the_same_directory() {
        let temp = tempfile::tempdir().unwrap();
        let wt = temp.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        let active = wt.to_string_lossy().into_owned();
        assert!(is_active_worktree(&wt, Some(std::ffi::OsStr::new(&active))));
        assert!(
            is_active_worktree(&wt.join("."), Some(std::ffi::OsStr::new(&active))),
            "dot suffix"
        );
        assert!(is_active_worktree(
            &temp.path().join("wt/../wt"),
            Some(std::ffi::OsStr::new(&active))
        ));
        #[cfg(unix)]
        {
            let link = temp.path().join("link");
            std::os::unix::fs::symlink(&wt, &link).unwrap();
            assert!(
                is_active_worktree(&link, Some(std::ffi::OsStr::new(&active))),
                "symlinked spelling"
            );
        }
        assert!(!is_active_worktree(
            temp.path(),
            Some(std::ffi::OsStr::new(&active))
        ));
        assert!(!is_active_worktree(&wt, None), "no active worktree");
    }

    #[test]
    fn explicit_worktree_keys_by_the_store_row_not_the_typed_spelling() {
        let temp = tempfile::tempdir().unwrap();
        let wt = temp.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        let row = wt.to_string_lossy().into_owned();
        let typed = temp.path().join("wt/../wt/.");
        assert_eq!(known_worktree_key(&typed, [row.as_str()]), Some(row));
        // Unknown to the store: the canonical path, never the raw spelling.
        let canonical = wt.canonicalize().unwrap().to_string_lossy().into_owned();
        assert_eq!(
            known_worktree_key(&typed, std::iter::empty()),
            Some(canonical)
        );
    }

    #[test]
    fn exact_store_key_wins_over_an_earlier_canonical_alias() {
        let temp = tempfile::tempdir().unwrap();
        let wt = temp.path().join("wt");
        std::fs::create_dir(&wt).unwrap();
        let alias = temp.path().join("alias");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&wt, &alias).unwrap();
        #[cfg(not(unix))]
        let alias = wt.clone();
        let alias_row = alias.to_string_lossy().into_owned();
        let exact_row = wt.to_string_lossy().into_owned();
        assert_eq!(
            known_worktree_key(&wt, [alias_row.as_str(), exact_row.as_str()]),
            Some(exact_row)
        );
    }
}

#[cfg(test)]
mod lane_tests {
    use super::*;
    use std::fs;

    /// A lane that is a copy of the repository: `.git/HEAD` on `branch`, a
    /// `Cargo.toml`, and one 17-byte artifact under `target/debug/`.
    fn checkout_lane(dir: &std::path::Path, branch: &str) {
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::write(dir.join(".git/HEAD"), format!("ref: refs/heads/{branch}\n")).unwrap();
        fs::write(dir.join("Cargo.toml"), b"[package]\nname = \"lane\"\n").unwrap();
        fs::create_dir_all(dir.join("target/debug")).unwrap();
        fs::write(dir.join("target/debug/artifact.bin"), [1u8; 17]).unwrap();
    }

    /// Backdate every file under `dir` so the lane reads as idle.
    fn backdate(dir: &std::path::Path, at: std::time::SystemTime) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                backdate(&entry.path(), at);
            } else {
                let file = fs::OpenOptions::new()
                    .write(true)
                    .open(entry.path())
                    .unwrap();
                file.set_times(fs::FileTimes::new().set_modified(at))
                    .unwrap();
            }
        }
    }

    fn row<'a>(lanes: &'a [LaneRow], name: &str) -> &'a LaneRow {
        lanes
            .iter()
            .find(|lane| lane.lane == name)
            .unwrap_or_else(|| panic!("no lane {name}"))
    }

    /// The dry-run report for `root`, exactly as `lanes()` builds it before an
    /// apply pass.
    fn report_for(root: &std::path::Path, now: u64) -> LaneReport {
        report_for_with_worktrees(root, now, &std::collections::HashSet::new())
    }

    fn report_for_with_worktrees(
        root: &std::path::Path,
        now: u64,
        live_worktrees: &std::collections::HashSet<String>,
    ) -> LaneReport {
        let lanes = lane_report(root, now, live_worktrees).unwrap();
        let total_bytes = lanes.iter().map(|lane| lane.bytes).sum();
        let build_bytes = lanes.iter().map(|lane| lane.build_bytes).sum();
        let eligible_bytes = lanes
            .iter()
            .filter(|lane| lane.eligibility == "eligible")
            .map(|lane| lane.build_bytes)
            .sum();
        LaneReport {
            root: root.to_string_lossy().into_owned(),
            unit: "apparent file bytes",
            scan_duration_ms: 1,
            total_bytes,
            build_bytes,
            eligible_bytes,
            lanes,
        }
    }

    fn removed_names(applied: &LaneApplyReport) -> Vec<&str> {
        applied
            .removed
            .iter()
            .map(|removal| removal.lane.as_str())
            .collect()
    }

    /// Two verified checkout lanes, each with a 17-byte artifact, both written
    /// `old` so the report classifies them eligible. Returns the tempdir (kept
    /// alive by the caller), the lanes root and the backdate instant.
    fn two_idle_lanes() -> (tempfile::TempDir, std::path::PathBuf, std::time::SystemTime) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("target").join("lanes");
        for (name, branch) in [("first", "first-branch"), ("second", "second-branch")] {
            checkout_lane(&root.join(name), branch);
        }
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86_400);
        backdate(&root, old);
        (temp, root, old)
    }

    #[test]
    fn apply_reclaims_eligible_lanes_and_keeps_checkout_sources() {
        let (_temp, root, _old) = two_idle_lanes();
        let now = u64::try_from(thegn_core::util::now()).unwrap();
        let report = report_for(&root, now);
        assert_eq!(
            report.eligible_bytes, 34,
            "both lanes are eligible build output"
        );

        let applied = apply_lane_plan(&root, &report, now, &std::collections::HashSet::new());
        let mut reclaimed_lanes = removed_names(&applied);
        reclaimed_lanes.sort_unstable();
        assert_eq!(reclaimed_lanes, ["first", "second"]);
        assert_eq!(applied.reclaimed_bytes, 34);
        assert!(applied.skipped.is_empty(), "{:?}", applied.skipped);

        for name in ["first", "second"] {
            assert!(
                !root.join(name).join("target").exists(),
                "{name} target gone"
            );
            assert!(
                root.join(name).join("Cargo.toml").is_file(),
                "{name} source kept"
            );
            assert!(
                root.join(name).join(".git/HEAD").is_file(),
                "{name} checkout evidence kept"
            );
        }
    }

    #[test]
    fn apply_skips_a_lane_that_became_active_after_the_report() {
        let (_temp, root, _old) = two_idle_lanes();
        let now = u64::try_from(thegn_core::util::now()).unwrap();
        let report = report_for(&root, now);

        // A build starts in `first` between the report and the apply.
        fs::write(root.join("first/target/debug/fresh.bin"), [2u8; 5]).unwrap();
        let applied = apply_lane_plan(&root, &report, now, &std::collections::HashSet::new());

        assert!(root.join("first/target/debug/artifact.bin").exists());
        assert_eq!(removed_names(&applied), ["second"]);
        let skipped = applied
            .skipped
            .iter()
            .find(|skip| skip.lane == "first")
            .expect("first is reported as skipped");
        // The spec's class for a lane that activated since the dry run.
        assert_eq!(skipped.eligibility, "held");
        assert!(
            skipped.reason.contains("build may be running"),
            "{}",
            skipped.reason
        );
    }

    #[test]
    fn apply_skips_a_lane_whose_cargo_lock_is_held() {
        let (_temp, root, _old) = two_idle_lanes();
        let now = u64::try_from(thegn_core::util::now()).unwrap();
        let report = report_for(&root, now);

        let lock_path = root.join("first/target/debug/.cargo-lock");
        fs::write(&lock_path, b"").unwrap();
        let held = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        held.try_lock().unwrap();

        let applied = apply_lane_plan(&root, &report, now, &std::collections::HashSet::new());
        assert!(root.join("first/target/debug/artifact.bin").exists());
        assert_eq!(removed_names(&applied), ["second"]);
        let skipped = applied
            .skipped
            .iter()
            .find(|skip| skip.lane == "first")
            .expect("first is reported as skipped");
        assert!(
            skipped.reason.contains("cargo build lock held"),
            "{}",
            skipped.reason
        );
        assert_eq!(skipped.eligibility, "held");
    }

    #[test]
    fn apply_skips_a_lane_whose_ownership_changed() {
        let (_temp, root, old) = two_idle_lanes();
        let now = u64::try_from(thegn_core::util::now()).unwrap();
        let report = report_for(&root, now);

        // The checkout now belongs to a different branch: the reported owner no
        // longer describes what is on disk.
        fs::write(root.join("first/.git/HEAD"), b"ref: refs/heads/other\n").unwrap();
        // Keep the lane idle so only the ownership change is under test.
        backdate(&root, old);
        let applied = apply_lane_plan(&root, &report, now, &std::collections::HashSet::new());

        assert!(root.join("first/target/debug/artifact.bin").exists());
        assert_eq!(removed_names(&applied), ["second"]);
        let skipped = applied
            .skipped
            .iter()
            .find(|skip| skip.lane == "first")
            .expect("first is reported as skipped");
        assert!(
            skipped.reason.contains("ownership changed"),
            "{}",
            skipped.reason
        );
        // Changed evidence is ambiguous, not a running build.
        assert_eq!(skipped.eligibility, "unknown");
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_lane_names_sharing_a_lossy_spelling_are_accounted_separately() {
        use std::os::unix::ffi::OsStrExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("target").join("lanes");
        fs::create_dir_all(&root).unwrap();
        let names = [b"a\xff".as_slice(), b"a\xfe".as_slice()];
        for name in names {
            let lane = root.join(std::ffi::OsStr::from_bytes(name));
            if fs::create_dir(&lane).is_err() {
                return; // The filesystem refuses non-UTF-8 names: not testable.
            }
            checkout_lane(&lane, "branch");
        }
        backdate(
            &root,
            std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86_400),
        );
        let now = u64::try_from(thegn_core::util::now()).unwrap();
        let report = report_for(&root, now);
        assert_eq!(report.lanes.len(), 2);
        assert!(report.lanes.iter().all(|lane| lane.lane == "a\u{FFFD}"));
        assert!(
            report
                .lanes
                .iter()
                .all(|lane| lane.eligibility == "eligible"),
            "{:?}",
            report.lanes
        );

        let applied = apply_lane_plan(&root, &report, now, &std::collections::HashSet::new());
        // Removal fails closed on the lossy path; each lane keeps its own
        // re-check record instead of one overwriting the other and the second
        // falling back to its stale dry-run `eligible` class.
        assert!(applied.removed.is_empty(), "{:?}", applied.removed);
        assert_eq!(applied.skipped.len(), 2);
        for skipped in &applied.skipped {
            assert_eq!(skipped.eligibility, "unknown", "{skipped:?}");
            assert!(skipped.reason.contains("unreadable"), "{}", skipped.reason);
        }
        for name in names {
            let lane = root.join(std::ffi::OsStr::from_bytes(name));
            assert!(lane.join("target/debug/artifact.bin").is_file());
        }
    }

    #[cfg(unix)]
    #[test]
    fn removal_and_skip_with_same_lossy_spelling_are_accounted_separately() {
        use std::os::unix::ffi::OsStrExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("target").join("lanes");
        let eligible = root.join("a\u{FFFD}");
        checkout_lane(&eligible, "branch");
        let untouched = root.join(std::ffi::OsStr::from_bytes(b"a\xff"));
        checkout_lane(&untouched, "branch");
        backdate(&root, three_days_ago());
        let now = u64::try_from(thegn_core::util::now()).unwrap();
        let report = report_for(&root, now);
        assert_eq!(report.lanes.len(), 2);
        assert!(report.lanes.iter().all(|lane| lane.lane == "a\u{FFFD}"));
        assert!(
            report
                .lanes
                .iter()
                .all(|lane| lane.eligibility == "eligible")
        );

        let applied = apply_lane_plan(&root, &report, now, &std::collections::HashSet::new());

        assert_eq!(applied.removed.len(), 1, "{:?}", applied.removed);
        assert_eq!(applied.skipped.len(), 1, "{:?}", applied.skipped);
        assert_eq!(applied.skipped[0].lane, "a\u{FFFD}");
        assert_eq!(applied.skipped[0].eligibility, "unknown");
        assert!(eligible.join("Cargo.toml").is_file());
        assert!(!eligible.join("target").exists());
        assert!(untouched.join("target/debug/artifact.bin").is_file());
    }

    #[test]
    fn apply_retries_the_remaining_lane_after_a_partial_cleanup() {
        let (_temp, root, old) = two_idle_lanes();
        let now = u64::try_from(thegn_core::util::now()).unwrap();
        let report = report_for(&root, now);

        // `second` becomes held after the report. Backdate the lock file so the
        // lane still looks idle by mtime once the lock is released — only the
        // lock, not recency, keeps it out of this pass.
        let lock_path = root.join("second/target/debug/.cargo-lock");
        fs::write(&lock_path, b"").unwrap();
        let held = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        held.try_lock().unwrap();
        backdate(&root.join("second"), old);

        let first_pass = apply_lane_plan(&root, &report, now, &std::collections::HashSet::new());
        assert_eq!(removed_names(&first_pass), ["first"]);
        assert_eq!(first_pass.reclaimed_bytes, 17);
        assert!(!root.join("first/target").exists());
        assert!(root.join("first/Cargo.toml").is_file());
        assert!(root.join("second/target/debug/artifact.bin").exists());

        // Once the lock is gone the still-reported lane is reclaimable without
        // re-planning: removal is per lane and the first pass left no partial
        // state behind.
        drop(held);
        let retry = apply_lane_plan(&root, &report, now, &std::collections::HashSet::new());
        assert_eq!(removed_names(&retry), ["second"]);
        assert_eq!(retry.reclaimed_bytes, 17);
        assert!(!root.join("second/target").exists());
        assert!(root.join("second/Cargo.toml").is_file());
    }

    #[test]
    fn lane_report_classifies_active_idle_locked_and_unowned_lanes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("target").join("lanes");
        let now = u64::try_from(thegn_core::util::now()).unwrap();

        checkout_lane(&root.join("active"), "active-branch");
        checkout_lane(&root.join("idle"), "idle-branch");
        checkout_lane(&root.join("locked"), "locked-branch");
        // A stale lane nobody claims: build output, but no checkout of its own.
        let unowned = root.join("unowned");
        fs::create_dir_all(unowned.join("target/debug")).unwrap();
        fs::write(unowned.join("Cargo.toml"), b"[package]\nname = \"lane\"\n").unwrap();
        fs::write(unowned.join("target/debug/artifact.bin"), [1u8; 17]).unwrap();
        // Not a build lane at all.
        fs::create_dir_all(root.join("scratch")).unwrap();
        fs::write(root.join("scratch/notes.md"), b"# notes\n").unwrap();

        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86_400);
        backdate(&root.join("idle"), old);
        backdate(&unowned, old);

        let lock_path = root.join("locked/target/debug/.cargo-lock");
        fs::write(&lock_path, b"").unwrap();
        let held = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        held.try_lock().unwrap();

        let lanes = lane_report(&root, now, &std::collections::HashSet::new()).unwrap();

        assert_eq!(lanes.len(), 5, "every lane directory is reported");

        let active = row(&lanes, "active");
        assert_eq!(active.kind, "checkout");
        assert_eq!(active.activity, "active");
        assert_eq!(active.eligibility, "held");
        assert_eq!(active.branch.as_deref(), Some("active-branch"));
        assert_eq!(
            active.owner.as_deref(),
            Some(root.join("active").to_string_lossy().as_ref()),
            "a lane that is its own checkout owns itself"
        );

        assert_eq!(row(&lanes, "idle").activity, "idle");
        assert_eq!(row(&lanes, "idle").eligibility, "eligible");

        let locked = row(&lanes, "locked");
        assert_eq!(locked.activity, "building");
        assert_eq!(locked.eligibility, "held");
        assert!(locked.activity_evidence.contains(".cargo-lock"));

        let unowned = row(&lanes, "unowned");
        assert_eq!(unowned.activity, "idle");
        assert_eq!(unowned.eligibility, "unknown");
        assert!(unowned.owner.is_none(), "ownership is not guessed");
        assert!(unowned.reason.contains("ownership unknown"));

        let scratch = row(&lanes, "scratch");
        assert_eq!(scratch.kind, "other");
        assert_eq!(scratch.eligibility, "unknown");
        assert_eq!(scratch.build_bytes, 0);

        // Four build lanes, 17 bytes each, and only the verified idle one is
        // eligible. Totals are in the same unit as the rows.
        assert_eq!(lanes.iter().map(|lane| lane.build_bytes).sum::<u64>(), 68);
        let eligible: u64 = lanes
            .iter()
            .filter(|lane| lane.eligibility == "eligible")
            .map(|lane| lane.build_bytes)
            .sum();
        assert_eq!(eligible, 17);

        // Read-only: every artifact still reads back byte for byte.
        for lane in ["active", "idle", "locked", "unowned"] {
            assert_eq!(
                fs::read(root.join(lane).join("target/debug/artifact.bin")).unwrap(),
                [1u8; 17],
                "{lane} contents are intact"
            );
        }
    }

    #[test]
    fn orphaned_gitdir_leaves_owner_unknown() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("lanes");
        let lane = root.join("orphan");
        checkout_lane(&lane, "tg/the-1");
        fs::remove_dir_all(lane.join(".git")).unwrap();
        fs::write(lane.join(".git"), b"gitdir: ../gone\n").unwrap();
        // A `.git` directory with no HEAD is no checkout either.
        let headless = root.join("headless");
        checkout_lane(&headless, "tg/the-2");
        fs::remove_file(headless.join(".git/HEAD")).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(48 * 3600);
        backdate(&root, old);

        let now = u64::try_from(thegn_core::util::now()).unwrap();
        let lanes = lane_report(&root, now, &std::collections::HashSet::new()).unwrap();
        for name in ["orphan", "headless"] {
            let lane = row(&lanes, name);
            assert!(lane.owner.is_none(), "{name} has no resolvable checkout");
            assert_eq!(lane.eligibility, "unknown");
        }
    }

    #[test]
    fn a_git_lane_with_a_debug_dir_is_never_removed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("target").join("lanes");
        let lane = root.join("rehearsal");
        fs::create_dir_all(lane.join(".git")).unwrap();
        fs::write(lane.join(".git/HEAD"), b"ref: refs/heads/rehearsal\n").unwrap();
        fs::create_dir_all(lane.join("debug")).unwrap();
        fs::write(lane.join("debug/artifact.bin"), [1u8; 17]).unwrap();
        fs::create_dir_all(lane.join("release-artifacts")).unwrap();
        fs::write(lane.join("release-artifacts/evidence.txt"), b"keep").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86_400);
        backdate(&root, old);
        let now = u64::try_from(thegn_core::util::now()).unwrap();

        let report = report_for(&root, now);
        assert_eq!(report.eligible_bytes, 0);
        assert_eq!(row(&report.lanes, "rehearsal").eligibility, "unknown");
        let applied = apply_lane_plan(&root, &report, now, &std::collections::HashSet::new());
        assert!(applied.removed.is_empty(), "{:?}", applied.removed);
        assert!(lane.join(".git/HEAD").is_file());
        assert!(lane.join("debug/artifact.bin").is_file());
        assert!(lane.join("release-artifacts/evidence.txt").is_file());
    }

    #[test]
    fn a_bare_target_lane_is_reported_unknown_and_kept() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("target").join("lanes");
        let lane = root.join("bare");
        fs::create_dir_all(lane.join("debug")).unwrap();
        fs::write(lane.join("debug/artifact.bin"), [1u8; 17]).unwrap();
        fs::write(lane.join(".rustc_info.json"), b"{}").unwrap();
        backdate(
            &root,
            std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86_400),
        );
        let now = u64::try_from(thegn_core::util::now()).unwrap();
        let report = report_for(&root, now);
        let bare = row(&report.lanes, "bare");
        assert_eq!(bare.eligibility, "unknown");
        assert!(bare.reason.contains("no owner marker"), "{}", bare.reason);
        assert!(
            apply_lane_plan(&root, &report, now, &std::collections::HashSet::new())
                .removed
                .is_empty()
        );
        assert!(lane.join("debug/artifact.bin").is_file());
    }

    /// A bare target lane: a `debug/` artifact and `.rustc_info.json`, no
    /// sources. Returns the lane path; the caller writes any marker and then
    /// backdates the tree.
    fn bare_lane(root: &std::path::Path, name: &str) -> std::path::PathBuf {
        let lane = root.join(name);
        fs::create_dir_all(lane.join("debug")).unwrap();
        fs::write(lane.join("debug/artifact.bin"), [1u8; 17]).unwrap();
        fs::write(lane.join(".rustc_info.json"), b"{}").unwrap();
        lane
    }

    fn write_marker(lane: &std::path::Path, creator: &std::path::Path, last_used_at: u64) {
        let owner = thegn_core::disk::LaneOwner {
            creator_path: creator.to_string_lossy().into_owned(),
            worktree_id: "wt-test".to_string(),
            created_at: 1,
            last_used_at,
        };
        let mut owner = owner;
        owner.worktree_id = owner.creator_path.clone();
        thegn_core::disk::write_lane_owner(lane, &owner).unwrap();
    }

    fn three_days_ago() -> std::time::SystemTime {
        std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86_400)
    }

    #[test]
    fn a_marked_bare_lane_whose_owner_is_gone_is_reclaimed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("target").join("lanes");
        let lane = bare_lane(&root, "bare");
        // The creator path is never created: the owner is provably gone.
        let creator = temp.path().join("deleted-worktree");
        write_marker(&lane, &creator, 1);
        backdate(&root, three_days_ago());
        let now = u64::try_from(thegn_core::util::now()).unwrap();
        let worktrees = [creator.to_string_lossy().into_owned()]
            .into_iter()
            .collect();
        let report = report_for_with_worktrees(&root, now, &worktrees);
        let bare = row(&report.lanes, "bare");
        assert_eq!(bare.eligibility, "eligible", "{}", bare.reason);
        let applied = apply_lane_plan(&root, &report, now, &worktrees);
        assert_eq!(
            removed_names(&applied),
            vec!["bare"],
            "{:?}",
            applied.skipped
        );
        assert!(applied.reclaimed_bytes > 0);
        assert!(!lane.exists());
    }

    #[test]
    fn a_hostile_owner_marker_cannot_inject_terminal_controls_into_human_output() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("target").join("lanes");
        let lane = bare_lane(&root, "bare");
        let hostile = "\u{1b}]0;owned\u{7}";
        let owner = thegn_core::disk::LaneOwner {
            creator_path: hostile.to_string(),
            worktree_id: hostile.to_string(),
            created_at: 1,
            last_used_at: 1,
        };
        thegn_core::disk::write_lane_owner(&lane, &owner).unwrap();
        backdate(&root, three_days_ago());
        let now = u64::try_from(thegn_core::util::now()).unwrap();
        let report = report_for(&root, now);
        let bare = row(&report.lanes, "bare");
        assert_eq!(bare.eligibility, "unknown");
        assert!(
            bare.reason.contains(hostile),
            "the exact owner identity must reach the reason: {}",
            bare.reason
        );

        let report_line = lane_display_line(bare);
        assert!(
            !report_line.chars().any(char::is_control),
            "{report_line:?}"
        );
        assert!(!report_line.contains('\u{1b}'), "{report_line:?}");

        let skip = LaneSkip {
            lane: bare.lane.clone(),
            eligibility: bare.eligibility.to_string(),
            reason: bare.reason.clone(),
        };
        let skip_line = skipped_display_line(&skip);
        assert!(!skip_line.chars().any(char::is_control), "{skip_line:?}");

        let removal = LaneRemoval {
            lane: bare.lane.clone(),
            path: format!("{}/{hostile}", bare.path),
            bytes: 17,
        };
        let removal_line = removed_display_line(&removal);
        assert!(
            !removal_line.chars().any(char::is_control),
            "{removal_line:?}"
        );
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(temp.path());
    }

    #[test]
    fn a_new_top_level_file_in_a_bare_lane_is_held_during_apply() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("target").join("lanes");
        let lane = bare_lane(&root, "bare");
        let creator = temp.path().join("deleted-worktree");
        write_marker(&lane, &creator, 1);
        backdate(&root, three_days_ago());
        let now = u64::try_from(thegn_core::util::now()).unwrap();
        let worktrees = [creator.to_string_lossy().into_owned()]
            .into_iter()
            .collect();
        let report = report_for_with_worktrees(&root, now, &worktrees);
        assert_eq!(row(&report.lanes, "bare").eligibility, "eligible");

        fs::write(lane.join("new-output.json"), b"fresh build output").unwrap();
        let applied = apply_lane_plan(&root, &report, now + 1, &worktrees);

        assert!(applied.removed.is_empty(), "{:?}", applied.removed);
        let skipped = applied
            .skipped
            .iter()
            .find(|skip| skip.lane == "bare")
            .expect("bare lane is reported as skipped");
        assert_eq!(skipped.eligibility, "held");
        assert!(lane.join("new-output.json").is_file());
    }

    #[test]
    fn deleting_the_newest_old_artifact_is_ambiguous_not_activity() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("target").join("lanes");
        let lane = root.join("checkout");
        checkout_lane(&lane, "branch");
        let older = lane.join("target/debug/older.bin");
        fs::write(&older, b"older").unwrap();
        let newest = lane.join("target/debug/newest.bin");
        fs::write(&newest, b"newest").unwrap();
        backdate(&root, three_days_ago());
        let now = u64::try_from(thegn_core::util::now()).unwrap();
        let report = report_for(&root, now);
        assert_eq!(row(&report.lanes, "checkout").eligibility, "eligible");

        fs::remove_file(newest).unwrap();
        let applied = apply_lane_plan(&root, &report, now, &std::collections::HashSet::new());

        assert!(applied.removed.is_empty(), "{:?}", applied.removed);
        let skipped = applied
            .skipped
            .iter()
            .find(|skip| skip.lane == "checkout")
            .expect("checkout lane is reported as skipped");
        assert_eq!(skipped.eligibility, "unknown");
        assert!(older.is_file());
    }

    #[test]
    fn shared_build_target_is_marked_and_disk_verifies_its_worktree_owner() {
        let temp = tempfile::tempdir().unwrap();
        let worktree = temp.path().join("owner-worktree");
        fs::create_dir_all(&worktree).unwrap();
        let owner_path = worktree
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut cfg = Config::default();
        cfg.disk.shared_target_dir = "target/lanes".into();

        let env = crate::build_cache::build_env_vars(&cfg, &worktree);
        let target = env
            .iter()
            .find(|(key, _)| key == "CARGO_TARGET_DIR")
            .map(|(_, value)| std::path::PathBuf::from(value))
            .expect("shared build env sets CARGO_TARGET_DIR");
        let marker = thegn_core::disk::read_lane_owner(&target)
            .expect("marker is readable")
            .expect("lane creation writes an owner marker");
        assert_eq!(marker.creator_path, owner_path);
        assert_eq!(marker.worktree_id, owner_path);
        assert!(marker.created_at > 0);
        assert!(marker.last_used_at > 0);

        fs::create_dir_all(target.join("debug")).unwrap();
        fs::write(target.join(".rustc_info.json"), b"{}").unwrap();
        fs::write(target.join("debug/artifact.bin"), b"built").unwrap();
        let root = worktree.join("target/lanes");
        let now = marker.last_used_at.saturating_add(60 * 60 * 24);
        let live_worktrees = [owner_path.clone()].into_iter().collect();
        let lanes = lane_report(&root, now, &live_worktrees).unwrap();
        let row = lanes
            .iter()
            .find(|row| row.path == target.to_string_lossy().as_ref())
            .expect("wt disk inventories the lane-created target");
        assert_eq!(row.kind, "build-dir");
        assert_eq!(row.eligibility, "unknown");
        assert!(row.reason.contains("still exists"), "{}", row.reason);
    }

    #[test]
    fn a_marked_bare_lane_with_a_relative_or_unrooted_owner_is_kept() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("target").join("lanes");
        let relative = bare_lane(&root, "relative");
        write_marker(&relative, std::path::Path::new("deleted-worktree"), 1);
        let unrooted = bare_lane(&root, "unrooted");
        write_marker(
            &unrooted,
            &temp.path().join("no-such-dir/deleted-worktree"),
            1,
        );
        backdate(&root, three_days_ago());
        let now = u64::try_from(thegn_core::util::now()).unwrap();
        let report = report_for(&root, now);
        for name in ["relative", "unrooted"] {
            assert_ne!(row(&report.lanes, name).eligibility, "eligible", "{name}");
        }
        assert!(
            apply_lane_plan(&root, &report, now, &std::collections::HashSet::new())
                .removed
                .is_empty()
        );
        assert!(relative.join("debug/artifact.bin").is_file());
        assert!(unrooted.join("debug/artifact.bin").is_file());
    }

    #[test]
    fn a_marked_bare_lane_whose_owner_exists_is_kept() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("target").join("lanes");
        let lane = bare_lane(&root, "bare");
        let creator = temp.path().join("live-worktree");
        fs::create_dir_all(&creator).unwrap();
        write_marker(&lane, &creator, 1);
        backdate(&root, three_days_ago());
        let now = u64::try_from(thegn_core::util::now()).unwrap();
        let worktrees = [creator.to_string_lossy().into_owned()]
            .into_iter()
            .collect();
        let report = report_for_with_worktrees(&root, now, &worktrees);
        let bare = row(&report.lanes, "bare");
        assert_ne!(bare.eligibility, "eligible");
        assert!(bare.reason.contains("still exists"), "{}", bare.reason);
        assert!(
            apply_lane_plan(&root, &report, now, &worktrees)
                .removed
                .is_empty()
        );
        assert!(lane.join("debug/artifact.bin").is_file());
    }

    #[test]
    fn a_marker_for_an_unregistered_or_mismatched_worktree_is_not_trusted() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("target").join("lanes");
        let stale = bare_lane(&root, "stale");
        let stale_creator = temp.path().join("removed-worktree");
        write_marker(&stale, &stale_creator, 1);

        let forged = bare_lane(&root, "forged");
        write_marker(&forged, &temp.path().join("removed-worktree"), 1);
        let forged_owner = thegn_core::disk::LaneOwner {
            creator_path: temp
                .path()
                .join("removed-worktree")
                .to_string_lossy()
                .into_owned(),
            worktree_id: "different-worktree".into(),
            created_at: 1,
            last_used_at: 1,
        };
        thegn_core::disk::write_lane_owner(&forged, &forged_owner).unwrap();

        backdate(&root, three_days_ago());
        let now = u64::try_from(thegn_core::util::now()).unwrap();
        let report = report_for(&root, now);
        let stale_row = row(&report.lanes, "stale");
        assert_eq!(stale_row.eligibility, "unknown");
        assert!(
            stale_row.reason.contains("not registered"),
            "{}",
            stale_row.reason
        );
        let forged_row = row(&report.lanes, "forged");
        assert_eq!(forged_row.eligibility, "unknown");
        assert!(
            forged_row.reason.contains("does not match"),
            "{}",
            forged_row.reason
        );
        assert!(
            apply_lane_plan(&root, &report, now, &std::collections::HashSet::new())
                .removed
                .is_empty()
        );
        assert!(stale.join("debug/artifact.bin").is_file());
        assert!(forged.join("debug/artifact.bin").is_file());
    }

    #[test]
    fn a_marked_bare_lane_without_a_worktree_id_is_kept() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("target").join("lanes");
        let lane = bare_lane(&root, "bare");
        let owner = thegn_core::disk::LaneOwner {
            creator_path: temp
                .path()
                .join("deleted-worktree")
                .to_string_lossy()
                .into_owned(),
            worktree_id: "  ".to_string(),
            created_at: 1,
            last_used_at: 1,
        };
        thegn_core::disk::write_lane_owner(&lane, &owner).unwrap();
        backdate(&root, three_days_ago());
        let now = u64::try_from(thegn_core::util::now()).unwrap();

        let report = report_for(&root, now);
        let bare = row(&report.lanes, "bare");
        assert_eq!(bare.eligibility, "unknown");
        assert!(bare.reason.contains("no worktree id"), "{}", bare.reason);
        assert!(
            apply_lane_plan(&root, &report, now, &std::collections::HashSet::new())
                .removed
                .is_empty()
        );
        assert!(lane.join("debug/artifact.bin").is_file());
    }

    #[test]
    fn a_marked_bare_lane_holding_git_is_never_removed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("target").join("lanes");
        let lane = bare_lane(&root, "bare");
        fs::create_dir_all(lane.join(".git")).unwrap();
        fs::write(lane.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let creator = temp.path().join("deleted-worktree");
        write_marker(&lane, &creator, 1);
        let worktrees = [creator.to_string_lossy().into_owned()]
            .into_iter()
            .collect();
        backdate(&root, three_days_ago());
        let now = u64::try_from(thegn_core::util::now()).unwrap();
        let report = report_for_with_worktrees(&root, now, &worktrees);
        let bare = row(&report.lanes, "bare");
        assert_ne!(bare.eligibility, "eligible");
        assert!(bare.reason.contains(".git"), "{}", bare.reason);
        assert!(
            apply_lane_plan(&root, &report, now, &worktrees)
                .removed
                .is_empty()
        );
        assert!(lane.join(".git/HEAD").is_file());
        assert!(lane.join("debug/artifact.bin").is_file());
    }

    #[test]
    fn a_marked_bare_lane_holding_sources_is_never_removed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("target").join("lanes");
        let lane = bare_lane(&root, "bare");
        fs::create_dir_all(lane.join("src")).unwrap();
        fs::write(lane.join("src/main.rs"), "fn main() {}\n").unwrap();
        let creator = temp.path().join("deleted-worktree");
        write_marker(&lane, &creator, 1);
        let worktrees = [creator.to_string_lossy().into_owned()]
            .into_iter()
            .collect();
        backdate(&root, three_days_ago());
        let now = u64::try_from(thegn_core::util::now()).unwrap();
        let report = report_for_with_worktrees(&root, now, &worktrees);
        let bare = row(&report.lanes, "bare");
        assert_ne!(bare.eligibility, "eligible");
        assert!(bare.reason.contains("source files"), "{}", bare.reason);
        assert!(
            apply_lane_plan(&root, &report, now, &worktrees)
                .removed
                .is_empty()
        );
        assert!(lane.join("src/main.rs").is_file());
        assert!(lane.join("debug/artifact.bin").is_file());
    }

    #[test]
    fn a_marked_bare_lane_recently_used_is_kept() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("target").join("lanes");
        let lane = bare_lane(&root, "bare");
        let now = u64::try_from(thegn_core::util::now()).unwrap();
        let creator = temp.path().join("deleted-worktree");
        write_marker(&lane, &creator, now);
        let worktrees = [creator.to_string_lossy().into_owned()]
            .into_iter()
            .collect();
        backdate(&root, three_days_ago());
        let report = report_for_with_worktrees(&root, now, &worktrees);
        let bare = row(&report.lanes, "bare");
        assert_ne!(bare.eligibility, "eligible");
        assert!(bare.reason.contains("shows use"), "{}", bare.reason);
        assert!(
            apply_lane_plan(&root, &report, now, &worktrees)
                .removed
                .is_empty()
        );
        assert!(lane.join("debug/artifact.bin").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn a_partial_removal_is_reported_retained_and_fails_the_command() {
        use std::os::unix::fs::PermissionsExt;
        let (_temp, root, _old) = two_idle_lanes();
        let now = u64::try_from(thegn_core::util::now()).unwrap();
        let report = report_for(&root, now);
        // A read-only directory cannot have its entries unlinked.
        let locked = root.join("second/target/debug");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
        if fs::File::create(locked.join("probe")).is_ok() {
            // Running as a user that ignores permissions (root): not testable.
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
            return;
        }

        let result = run_lane_apply(&root, &report, now, false);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(result.is_err(), "a failed removal must exit non-zero");
        assert!(!root.join("first/target").exists());
        assert!(
            root.join("second/target/debug").exists(),
            "the read-only directory survives the failed removal"
        );
        assert!(root.join("second/Cargo.toml").is_file());
    }

    #[test]
    fn linked_worktree_git_file_names_its_branch() {
        let temp = tempfile::tempdir().unwrap();
        let lane = temp.path().join("lane");
        let git_dir = temp.path().join("git").join("worktrees").join("lane");
        fs::create_dir_all(&git_dir).unwrap();
        fs::create_dir_all(&lane).unwrap();
        fs::write(git_dir.join("HEAD"), b"ref: refs/heads/tg/the-1\n").unwrap();
        // Git writes the gitdir relative to the checkout.
        fs::write(lane.join(".git"), b"gitdir: ../git/worktrees/lane\n").unwrap();

        let (owner, branch) = lane_checkout(&lane);
        assert_eq!(owner.as_deref(), Some(lane.to_string_lossy().as_ref()));
        assert_eq!(branch.as_deref(), Some("tg/the-1"));

        // A detached HEAD still has a checkout to attribute, but no branch.
        fs::write(
            git_dir.join("HEAD"),
            b"0123456789abcdef0123456789abcdef01234567\n",
        )
        .unwrap();
        let (owner, branch) = lane_checkout(&lane);
        assert!(owner.is_some());
        assert!(branch.is_none());
    }
}
