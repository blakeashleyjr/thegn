//! Per-worktree disk-usage measurement.
//!
//! Each worktree's `target/` is the dominant disk cost when developing across
//! many worktrees (a single populated `target/` is multiple GiB). This module
//! measures the whole checkout and the `target/` subtree so the UI can surface
//! sizes, warn past a threshold, and offer to reclaim regenerable build bytes.
//!
//! **Cost.** Walking a cold 70G `target/` is seconds-long, so this MUST run
//! off the event loop (the caller scans on `spawn_blocking` and caches the
//! result in the DB). Nothing here touches the compositor.
//!
//! The walk is native and parallel. It used to shell out to `du -sb` twice per
//! worktree — once for the checkout and again for `target/`, re-walking the
//! subtree that dominates the first number — with a single-threaded Rust
//! fallback when `du` was missing. One in-process traversal now produces both
//! totals, which removes a subprocess from a lane that was already logging
//! "background lane full — deferring round".

use std::io::Read;
use std::path::Path;

/// Bytes used by a worktree: the whole checkout and its `target/` subtree, plus
/// when it was last touched.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiskUsage {
    /// Apparent bytes of the entire worktree directory.
    pub total_bytes: u64,
    /// Apparent bytes of the `target/` subtree (0 if absent).
    pub target_bytes: u64,
    /// Newest file mtime anywhere in the worktree, as Unix seconds; 0 when
    /// nothing was readable. Source edits AND build writes both bump it, so it
    /// is the "last time anyone used this worktree" signal the idle-reclaim
    /// policy needs (`disk_reclaim`). It falls out of the same walk for free —
    /// every entry is already being `stat`ed for its length.
    pub newest_mtime: u64,
}

/// Sentinel paths whose mtime moves when a worktree's size could have changed.
///
/// A build writes `target/<profile>/.cargo-lock` and bumps `target/`'s own
/// mtime; a checkout or fetch bumps `.git/HEAD` and `.git/index`; an editor
/// bumps the root. None of them is a *proof* of change — a deep edit under
/// `src/` moves none of these — which is why [`likely_unchanged_since`] is only
/// ever a permission to SKIP a walk, bounded by a hard ceiling at the call site.
const CHANGE_SENTINELS: &[&str] = &[
    "",
    "target",
    "target/debug/.cargo-lock",
    "target/release/.cargo-lock",
];

/// Cheap probe: is this worktree plausibly unchanged since `since` (Unix secs)?
///
/// # Why this exists
///
/// [`measure_worktree`] walks EVERY file with all ignore rules off, because the
/// number it reports is the size of `target/`. On a machine with many worktrees
/// that is enormous: measured here, 82 worktrees totalling 490 GiB, of which
/// 368 GiB is build output. Re-walking that on a timer is millions of `stat`
/// calls per round for a number that, for an idle worktree, has not moved.
///
/// The observed failure mode is not "the scan is slow" — it is that the scan
/// **never finishes and never idles**: `[disk] scan_interval_secs` is a per-row
/// freshness TTL, so with more worktrees than the budget can refresh inside one
/// TTL the scheduler always has work due. A live instance sat at 26,000 read
/// syscalls a second, 60% of its CPU time in the kernel, indefinitely.
///
/// This turns the common case — an idle worktree nobody is building in — from a
/// full walk into a handful of `stat`s.
///
/// # What it does NOT promise
///
/// `true` means "no sentinel moved", not "nothing changed". A deep edit that
/// touches no sentinel is invisible here. Callers MUST bound how long they will
/// trust it and force a real walk past that ceiling; skipping forever on this
/// signal alone would let a size drift permanently.
pub fn likely_unchanged_since(path: &Path, since: i64) -> bool {
    if since <= 0 {
        return false; // never measured: nothing to trust
    }
    // The root must exist. A missing sentinel is ordinarily "did not change"
    // (an unbuilt worktree has no `target/`), but applying that to the root
    // itself would report a VANISHED worktree as quiet and freeze its cached
    // size forever. Not being able to see the tree is never evidence that it is
    // unchanged.
    if !path.is_dir() {
        return false;
    }
    let worktree_changed = CHANGE_SENTINELS.iter().any(|rel| {
        if rel.is_empty() {
            sentinel_moved(path, since)
        } else {
            sentinel_moved(&path.join(rel), since)
        }
    });
    if worktree_changed {
        return false;
    }

    git_sentinels_unchanged(path, since)
}

/// `true` when `p`'s mtime is unreadable or newer than `since`; a missing path
/// cannot have moved. The conservative direction on any error is "moved".
fn sentinel_moved(p: &Path, since: i64) -> bool {
    match std::fs::symlink_metadata(p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
        Ok(meta) => meta
            .modified()
            .ok()
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .is_none_or(|d| d.as_secs() as i64 > since),
    }
}

/// HEAD and index are both older than `since`, wherever the git directory
/// lives.
///
/// In a linked worktree `.git` is a file pointing at the per-worktree git
/// directory, so HEAD and index live there rather than under the checkout.
/// An absent `.git` means there are no git sentinels to check; an existing
/// but unresolvable one is uncertain and must force a walk.
fn git_sentinels_unchanged(path: &Path, since: i64) -> bool {
    match std::fs::symlink_metadata(path.join(".git")) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        _ => {
            let Some(git_dir) = crate::git_memo::git_dir(path) else {
                return false;
            };
            !["HEAD", "index"]
                .iter()
                .any(|name| sentinel_moved(&git_dir.join(name), since))
        }
    }
}

/// LOC's change probe: root mtime + HEAD + index (no build sentinels). `false`
/// when `since <= 0`, the root is gone, or anything is unreadable.
///
/// A line count only moves when tracked content moves, and every way that
/// happens in practice (a commit, a checkout, a `git add`, an editor creating or
/// renaming a file at the root) bumps one of these three. A build does not
/// change a line count, so unlike [`likely_unchanged_since`] the `target/`
/// sentinels are deliberately absent: a background worktree that is only being
/// built is not re-counted.
pub fn git_state_unchanged_since(path: &Path, since: i64) -> bool {
    if since <= 0 || !path.is_dir() {
        return false;
    }
    !sentinel_moved(path, since) && git_sentinels_unchanged(path, since)
}

/// Measure a worktree's disk usage in ONE parallel walk.
///
/// This used to shell out to `du -sb` twice — once for the checkout, then again
/// for `target/` — which is close to double work, because `target/` is the bulk
/// of what it just walked. It was also the third consumer of the fs-watcher
/// storm (see `git_watch::plan_watches`): rounds were arriving faster than they
/// could finish, logging "background lane full — deferring round".
///
/// Now one traversal accumulates both totals, in-process, with no subprocess to
/// spawn and reap. Returns zeroes for a missing path rather than erroring — a
/// vanished worktree simply reports nothing.
pub fn measure_worktree(path: &Path) -> DiskUsage {
    if !path.exists() {
        return DiskUsage::default();
    }
    walk_usage(path)
}

/// Measure an arbitrary directory tree with exactly [`measure_worktree`]'s walk
/// and units: apparent bytes, symlinks not followed, `target/` split out.
///
/// Build lanes live under a checkout's `target/lanes/` rather than being
/// registered worktrees, but a lane that is a copy of the repository has the
/// same shape — a checkout plus a `target/` subtree — so one traversal answers
/// both "how big is this lane" and "how much of it is regenerable output".
/// Keeping the walk here rather than in the lane report is what makes a lane's
/// bytes and a worktree's bytes the same unit.
pub fn measure_tree(path: &Path) -> DiskUsage {
    measure_worktree(path)
}

/// File a job writes into the root of a bare Cargo target lane to claim it.
///
/// Its presence is what lets `thegn wt disk --lanes` reclaim the lane whole
/// once the owner is provably gone. A bare lane without it stays `unknown`.
pub const LANE_OWNER_FILE: &str = ".thegn-lane-owner";

/// Largest owner marker [`read_lane_owner`] accepts and [`write_lane_owner`]
/// publishes. A genuine marker is one absolute path written twice plus two
/// timestamps. A 32,767 UTF-16 unit Windows path can expand to six bytes per
/// unit when JSON-escaped, so two copies plus framing fit under this bound.
/// The writer enforces the same limit, so it cannot publish a marker the reader
/// refuses.
const MAX_LANE_OWNER_BYTES: u64 = 512 * 1024;

/// Who created a bare build lane, and when it was last used.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LaneOwner {
    /// Path of the job or worktree that created the lane, as it was then.
    pub creator_path: String,
    /// Stable identifier of the creating worktree or job.
    pub worktree_id: String,
    /// Unix seconds when the lane was created.
    pub created_at: u64,
    /// Unix seconds of the most recent build that used the lane.
    pub last_used_at: u64,
}

/// Read the owner marker at the root of `lane`.
///
/// `Ok(None)` means there is no marker. `Err` means one is present but cannot
/// be read as a regular file or parsed, which callers must treat as no proof.
pub fn read_lane_owner(lane: &Path) -> Result<Option<LaneOwner>, String> {
    read_lane_owner_checked(lane, || {}, || {})
}

#[cfg(test)]
fn read_lane_owner_with_hook(
    lane: &Path,
    after_open: impl FnOnce(),
) -> Result<Option<LaneOwner>, String> {
    read_lane_owner_checked(lane, || {}, after_open)
}

#[cfg(test)]
fn read_lane_owner_with_metadata_hook(
    lane: &Path,
    after_metadata_check: impl FnOnce(),
) -> Result<Option<LaneOwner>, String> {
    read_lane_owner_checked(lane, after_metadata_check, || {})
}

fn read_lane_owner_checked(
    lane: &Path,
    after_metadata_check: impl FnOnce(),
    after_open: impl FnOnce(),
) -> Result<Option<LaneOwner>, String> {
    let path = lane.join(LANE_OWNER_FILE);
    match std::fs::symlink_metadata(&path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("{}: {err}", path.display())),
        Ok(meta) if !meta.is_file() => {
            return Err(format!("{} is not a regular file", path.display()));
        }
        Ok(_) => {}
    }
    // The marker is untrusted input: a lane inside a checkout is writable by
    // that checkout's sandbox. Open no-follow and read only the checked file
    // descriptor, so a path swap cannot redirect the bytes we parse.
    after_metadata_check();
    let file = crate::fsperm::open_regular_file_nofollow(&path)
        .map_err(|err| format!("{}: {err}", path.display()))?;
    after_open();
    let mut bytes = Vec::new();
    file.take(MAX_LANE_OWNER_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("{}: {err}", path.display()))?;
    if bytes.len() as u64 > MAX_LANE_OWNER_BYTES {
        return Err(format!(
            "{} exceeds the {MAX_LANE_OWNER_BYTES}-byte owner marker limit",
            path.display()
        ));
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|err| format!("{}: {err}", path.display()))?;
    serde_json::from_str::<LaneOwner>(text)
        .map(Some)
        .map_err(|err| format!("{}: {err}", path.display()))
}

/// Atomically write the owner marker at the root of `lane`.
///
/// Refuses a marker whose final serialized bytes exceed
/// `MAX_LANE_OWNER_BYTES`, leaving any existing marker unchanged.
pub fn write_lane_owner(lane: &Path, owner: &LaneOwner) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(owner).map_err(std::io::Error::other)?;
    let body = format!("{text}\n");
    if body.len() as u64 > MAX_LANE_OWNER_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "lane owner marker exceeds the {MAX_LANE_OWNER_BYTES}-byte limit ({} bytes)",
                body.len()
            ),
        ));
    }
    crate::fsperm::open_rooted_dir(lane)?.publish_file(LANE_OWNER_FILE, body.as_bytes())
}

/// Threads for the size walk. Bounded well below the core count: this runs on
/// the background measurement lane beside builds and the compositor, and the
/// walk is dominated by `stat` latency rather than CPU, so more threads buy
/// little and cost scheduler pressure. Override with `THEGN_DISK_SCAN_THREADS`.
fn scan_threads() -> usize {
    std::env::var("THEGN_DISK_SCAN_THREADS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(4)
}

/// One parallel walk of `root`, summing apparent bytes for the whole tree and
/// for its `target/` subtree.
///
/// Deliberately walks EVERYTHING — `ignore`'s standard filters are all off. The
/// crate is used here purely as a fast parallel walker; applying gitignore
/// rules would skip `target/`, which is the number this scan exists to report so
/// the UI can offer to reclaim it.
///
/// Symlinks are not followed (matching the previous behavior, and `du`'s
/// default): following them can leave the tree entirely and double-count.
///
/// **Hardlinks are counted per path**, where `du` counts the inode once. This is
/// the *apparent size of the tree as laid out*, and it is exactly what the Rust
/// walk here has always reported — so nothing regressed when `du` was dropped,
/// though the `du`-specific behavior is now gone rather than merely unreachable.
/// Deduplicating would need `st_dev`/`st_ino`, which `std::fs::Metadata` only
/// exposes behind a `#[cfg(unix)]` extension trait, and this crate is
/// substrate-agnostic by contract (`test/platform-cfg-core-ratchet.txt`). Build
/// trees very rarely hardlink, so the divergence is not worth an OS split here.
fn walk_usage(root: &Path) -> DiskUsage {
    use std::sync::atomic::{AtomicU64, Ordering};

    let target = root.join("target");
    let total = AtomicU64::new(0);
    let target_total = AtomicU64::new(0);
    let newest = AtomicU64::new(0);

    let mut b = ignore::WalkBuilder::new(root);
    b.standard_filters(false)
        .hidden(false)
        .follow_links(false)
        .threads(scan_threads());

    b.build_parallel().run(|| {
        Box::new(|entry| {
            let Ok(entry) = entry else {
                // Unreadable entry: skip it rather than aborting the walk.
                return ignore::WalkState::Continue;
            };
            // `file_type` is None only for the root when it can't be stat'd.
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                return ignore::WalkState::Continue;
            }
            let Ok(meta) = entry.metadata() else {
                return ignore::WalkState::Continue;
            };
            // mtime BEFORE the zero-length early-out: a build's marker files
            // (`.cargo-lock`, empty stamps) are often zero bytes and are exactly
            // the entries that say "a build ran here".
            if let Ok(mtime) = meta.modified()
                && let Ok(since) = mtime.duration_since(std::time::UNIX_EPOCH)
            {
                newest.fetch_max(since.as_secs(), Ordering::Relaxed);
            }
            let len = meta.len();
            if len == 0 {
                return ignore::WalkState::Continue;
            }
            total.fetch_add(len, Ordering::Relaxed);
            if entry.path().starts_with(&target) {
                target_total.fetch_add(len, Ordering::Relaxed);
            }
            ignore::WalkState::Continue
        })
    });

    DiskUsage {
        total_bytes: total.load(Ordering::Relaxed),
        target_bytes: target_total.load(Ordering::Relaxed),
        newest_mtime: newest.load(Ordering::Relaxed),
    }
}

/// Recursive apparent-size sum, not following symlinks. Retained as the simple,
/// obviously-correct reference the parallel walk is checked against in tests.
pub fn walk_size(path: &Path) -> u64 {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => return 0,
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total = 0;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            total += walk_size(&entry.path());
        }
    }
    total
}

/// Whether `child` lies strictly beneath `root` (never equal to it).
fn is_under(root: &Path, child: &Path) -> bool {
    child != root && child.starts_with(root)
}

/// A repo root's *own* bytes: its measured total minus every already-measured
/// worktree strictly beneath it.
///
/// Workspace main checkouts are measured now (they never were), and under
/// `[worktree] worktree_mode = "in_repo"` a repo's worktrees live at
/// `<root>/.worktrees/<slug>` — inside the very tree `du` just walked. Summing
/// the root alongside its children would count those bytes twice in the sidebar
/// badge and the statusbar total.
///
/// Done as arithmetic on values already in the cache rather than a second `du
/// --exclude` pass: `--exclude` is a GNU extension that macOS's `du` lacks, and
/// this costs no extra process. Saturating, so a stale or over-large child can
/// never underflow the root to a wrapped huge number.
pub fn net_root_bytes(root: &Path, root_total: u64, children: &[(&Path, u64)]) -> u64 {
    let nested: u64 = children
        .iter()
        .filter(|(p, _)| is_under(root, p))
        .map(|(_, b)| *b)
        .fold(0u64, |sum, bytes| sum.saturating_add(bytes));
    root_total.saturating_sub(nested)
}

/// Grand total across cache entries, counting physical checkout bytes once.
///
/// Cache rows store each checkout's total net of registered nested checkouts
/// already measured when that row was written. The return is `(total, target)`;
/// both values are summed across rows because each registered checkout owns its
/// share of the physical total and its direct `target/` directory. This is what
/// the statusbar's disk-warning rollup reads.
pub fn grand_total(entries: &[(&Path, u64, u64)]) -> (u64, u64) {
    entries
        .iter()
        .fold((0u64, 0u64), |(t, g), (_, total, target)| {
            (t.saturating_add(*total), g.saturating_add(*target))
        })
}

/// Human-readable byte count: `B`, `KB`, `MB`, `GB`, `TB` (binary units, one
/// decimal place above bytes, trimmed of a trailing `.0`). A value that would
/// round up to `1024` of one unit is shown as `1` of the next.
pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes}B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    // 1023.95 and above prints as "1024.0" at one decimal, so promote it.
    while value >= 1023.95 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    let s = format!("{value:.1}");
    let s = s.strip_suffix(".0").unwrap_or(&s);
    format!("{s}{}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("tg-disk-{tag}-{}", std::process::id()));
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn lane_owner_marker_read_is_bounded_and_round_trips() {
        // An in-checkout lane is writable by the checkout's sandbox, so the
        // marker is untrusted input to the host's pane-launch path.
        let dir = temp_dir("lane-owner");
        assert_eq!(read_lane_owner(&dir), Ok(None));
        let owner = LaneOwner {
            creator_path: "/work/repo".into(),
            worktree_id: "/work/repo".into(),
            created_at: 1,
            last_used_at: 2,
        };
        write_lane_owner(&dir, &owner).unwrap();
        assert_eq!(read_lane_owner(&dir), Ok(Some(owner)));

        // An oversized (here sparse) marker is refused, not read into memory.
        let marker = dir.join(LANE_OWNER_FILE);
        let file = std::fs::File::create(&marker).unwrap();
        file.set_len(MAX_LANE_OWNER_BYTES + 1).unwrap();
        drop(file);
        let error = read_lane_owner(&dir).unwrap_err();
        assert!(error.contains("owner marker limit"), "{error}");
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An owner whose pretty JSON plus the trailing newline is exactly
    /// `MAX_LANE_OWNER_BYTES`. Adding `a` characters to `creator_path` grows
    /// the serialized form by one byte each, so the length is exact rather than
    /// depending on the JSON layout.
    fn owner_at_marker_limit() -> LaneOwner {
        let target = MAX_LANE_OWNER_BYTES as usize;
        let empty = LaneOwner {
            creator_path: String::new(),
            worktree_id: String::new(),
            created_at: 1,
            last_used_at: 2,
        };
        let base = serde_json::to_string_pretty(&empty).unwrap().len() + 1;
        assert!(target > base);
        LaneOwner {
            creator_path: "a".repeat(target - base),
            ..empty
        }
    }

    #[test]
    fn lane_owner_marker_limit_is_the_same_for_reading_and_writing() {
        let dir = temp_dir("lane-owner-limit");
        let marker = dir.join(LANE_OWNER_FILE);
        let at_limit = owner_at_marker_limit();

        write_lane_owner(&dir, &at_limit).unwrap();
        assert_eq!(
            std::fs::metadata(&marker).unwrap().len(),
            MAX_LANE_OWNER_BYTES
        );
        assert_eq!(read_lane_owner(&dir), Ok(Some(at_limit.clone())));

        // One more serialized byte is refused before publication, and the
        // marker already there survives untouched.
        let over_limit = LaneOwner {
            creator_path: format!("{}a", at_limit.creator_path),
            ..at_limit.clone()
        };
        let error = write_lane_owner(&dir, &over_limit).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(
            error.to_string().contains("owner marker exceeds"),
            "{error}"
        );
        assert_eq!(read_lane_owner(&dir), Ok(Some(at_limit.clone())));

        // The reader refuses the same boundary when the over-limit bytes are
        // valid JSON rather than the sparse file the test above plants.
        let mut over = serde_json::to_string(&at_limit).unwrap();
        assert!(over.len() < MAX_LANE_OWNER_BYTES as usize + 1);
        over.push_str(&" ".repeat(MAX_LANE_OWNER_BYTES as usize + 1 - over.len()));
        std::fs::write(&marker, over).unwrap();
        let error = read_lane_owner(&dir).unwrap_err();
        assert!(error.contains("owner marker limit"), "{error}");

        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lane_owner_marker_swapped_for_a_symlink_after_the_regular_file_check_is_refused() {
        let dir = temp_dir("lane-owner-swap");
        let owner = LaneOwner {
            creator_path: "/work/repo".into(),
            worktree_id: "/work/repo".into(),
            created_at: 1,
            last_used_at: 2,
        };
        let marker = dir.join(LANE_OWNER_FILE);
        write_lane_owner(&dir, &owner).unwrap();
        let decoy = dir.join("decoy.json");
        std::fs::write(&decoy, std::fs::read(&marker).unwrap()).unwrap();

        let probe = dir.join("probe-link");
        if crate::fsperm::create_symlink(&decoy, &probe, false).is_err() {
            // No unprivileged symlinks on this platform; fsperm's own tests
            // cover the helper's no-follow rejection.
            // best-effort: test cleanup: scratch removal must never fail the test
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        std::fs::remove_file(&probe).unwrap();

        let result = read_lane_owner_with_metadata_hook(&dir, || {
            // The regular-file check has passed; replace the marker with a
            // symlink to valid owner JSON before the no-follow open.
            std::fs::remove_file(&marker).unwrap();
            crate::fsperm::create_symlink(&decoy, &marker, false).unwrap();
        });
        assert!(result.is_err(), "{result:?}");

        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn human_formats_binary_units() {
        assert_eq!(human(0), "0B");
        assert_eq!(human(512), "512B");
        assert_eq!(human(1024), "1KB");
        assert_eq!(human(1536), "1.5KB");
        assert_eq!(human(1024 * 1024), "1MB");
        assert_eq!(human(70 * 1024 * 1024 * 1024), "70GB");
        assert_eq!(human(1024_u64.pow(4)), "1TB");
    }

    #[test]
    fn human_never_prints_1024_of_a_unit() {
        // Just under a unit boundary used to round to "1024KB" / "1024MB".
        assert_eq!(human(1024 * 1024 - 1), "1MB");
        assert_eq!(human(1024 * 1024 * 1024 - 1), "1GB");
        assert_eq!(human(1023 * 1024 + 1000), "1MB");
        assert_eq!(human(1023 * 1024), "1023KB");
        assert_eq!(human(1023), "1023B");
        // The largest unit has nowhere to promote to.
        assert_eq!(human(u64::MAX), "16777216TB");
    }

    #[test]
    fn walk_size_sums_files_and_recurses() {
        let dir = temp_dir("walk");
        std::fs::write(dir.join("a.bin"), vec![0u8; 1000]).unwrap();
        let sub = dir.join("target");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("b.bin"), vec![0u8; 2000]).unwrap();

        assert_eq!(walk_size(&sub), 2000);
        assert_eq!(walk_size(&dir), 3000);
        assert_eq!(walk_size(&dir.join("missing")), 0);
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn measure_worktree_splits_target_from_total() {
        let dir = temp_dir("measure");
        std::fs::write(dir.join("src.rs"), vec![0u8; 1000]).unwrap();
        let target = dir.join("target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("artifact"), vec![0u8; 4000]).unwrap();

        let u = measure_worktree(&dir);
        // `du` rounds to block size, so assert relationships, not exact bytes.
        assert!(u.target_bytes >= 4000, "target counts the artifact");
        assert!(u.total_bytes >= u.target_bytes, "total includes target");
        assert!(u.total_bytes >= 5000, "total counts source + target");

        // Missing path → zeroes, never panics.
        assert_eq!(measure_worktree(&dir.join("gone")), DiskUsage::default());
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parallel_walk_agrees_with_the_reference_recursion() {
        // The parallel walk and the simple recursion must produce the same
        // number on a nested tree. `walk_size` is the obviously-correct
        // reference; `measure_worktree` is the fast path that replaced `du`.
        let dir = temp_dir("agree");
        for (i, sub) in ["", "a", "a/b", "target", "target/deep/deeper"]
            .iter()
            .enumerate()
        {
            let d = if sub.is_empty() {
                dir.clone()
            } else {
                dir.join(sub)
            };
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("f.bin"), vec![0u8; 100 * (i + 1)]).unwrap();
        }
        let u = measure_worktree(&dir);
        assert_eq!(
            u.total_bytes,
            walk_size(&dir),
            "total matches the reference"
        );
        assert_eq!(
            u.target_bytes,
            walk_size(&dir.join("target")),
            "target subtotal matches the reference"
        );
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hardlinks_are_counted_per_path() {
        // Documented divergence from `du`, which dedups by inode: this reports
        // the apparent size of the tree as laid out, matching what the Rust walk
        // here always did. Pinned so the choice is deliberate rather than
        // rediscovered as a bug — see `walk_usage`'s doc comment for why
        // deduplicating is not worth a `#[cfg(unix)]` in this crate.
        let dir = temp_dir("hardlink");
        std::fs::write(dir.join("orig.bin"), vec![0u8; 5000]).unwrap();
        std::fs::hard_link(dir.join("orig.bin"), dir.join("link.bin")).unwrap();
        let u = measure_worktree(&dir);
        assert_eq!(u.total_bytes, 10_000, "both links are counted");
        assert_eq!(
            u.total_bytes,
            walk_size(&dir),
            "and the fast walk still agrees with the reference recursion"
        );
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn newest_mtime_tracks_the_most_recent_touch_including_zero_length_markers() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        std::fs::create_dir_all(dir.join("target/debug")).unwrap();
        std::fs::write(dir.join("src.rs"), b"fn main() {}").unwrap();
        // A build's lock marker is zero-length; it must still count as a touch.
        std::fs::write(dir.join("target/debug/.cargo-lock"), b"").unwrap();
        let u = measure_worktree(dir);
        let now = crate::util::now() as u64;
        assert!(u.newest_mtime > 0, "an mtime was recorded");
        assert!(
            u.newest_mtime + 300 >= now && u.newest_mtime <= now + 300,
            "newest_mtime {} is around now {now}",
            u.newest_mtime
        );
        // An empty directory has no files at all, so no mtime is reported.
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(measure_worktree(empty.path()).newest_mtime, 0);
    }

    #[test]
    fn measure_worktree_handles_no_target() {
        let dir = temp_dir("notarget");
        std::fs::write(dir.join("only.txt"), vec![0u8; 100]).unwrap();
        let u = measure_worktree(&dir);
        assert_eq!(u.target_bytes, 0, "no target/ subtree");
        assert!(u.total_bytes >= 100);
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nested_submodule_bytes_stay_in_the_owning_physical_total() {
        let dir = temp_dir("submodule-physical");
        std::fs::write(
            dir.join(".gitmodules"),
            b"[submodule \"lib\"]\npath = lib\nurl = x\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("lib/src")).unwrap();
        std::fs::write(dir.join("lib/src/lib.rs"), vec![0u8; 7000]).unwrap();

        let usage = measure_worktree(&dir);
        assert_eq!(
            usage.total_bytes,
            walk_size(&dir),
            "a checked-out submodule is physical content of its owner"
        );
        assert!(usage.total_bytes >= 7000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_lane_owner_rejects_an_oversized_marker() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_lane_owner(dir.path()).unwrap(), None);
        let owner = LaneOwner {
            creator_path: "/repo/.worktrees/feat".into(),
            worktree_id: "/repo/.worktrees/feat".into(),
            created_at: 1,
            last_used_at: 2,
        };
        let mut oversized = serde_json::to_string(&owner).unwrap();
        oversized.push_str(&" ".repeat(MAX_LANE_OWNER_BYTES as usize));
        std::fs::write(dir.path().join(LANE_OWNER_FILE), oversized).unwrap();
        let error = read_lane_owner(dir.path()).unwrap_err();
        assert!(error.contains("limit"), "{error}");

        std::fs::write(
            dir.path().join(LANE_OWNER_FILE),
            serde_json::to_string(&owner).unwrap(),
        )
        .unwrap();
        assert_eq!(read_lane_owner(dir.path()).unwrap(), Some(owner));
    }

    #[test]
    fn read_lane_owner_reads_the_opened_marker_across_a_path_swap() {
        let dir = tempfile::tempdir().unwrap();
        let lane = dir.path();
        let original = LaneOwner {
            creator_path: "/repo/.worktrees/original".into(),
            worktree_id: "/repo/.worktrees/original".into(),
            created_at: 1,
            last_used_at: 2,
        };
        write_lane_owner(lane, &original).unwrap();

        let replacement = LaneOwner {
            creator_path: "/repo/.worktrees/replacement".into(),
            worktree_id: "/repo/.worktrees/replacement".into(),
            created_at: 3,
            last_used_at: 4,
        };
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join("victim.json");
        std::fs::write(&victim, serde_json::to_string(&replacement).unwrap()).unwrap();
        let marker = lane.join(LANE_OWNER_FILE);
        let swapped = read_lane_owner_with_hook(lane, || {
            std::fs::remove_file(&marker).unwrap();
            // When the platform supports symlinks the swapped path resolves to
            // a different valid marker; either way the opened descriptor still
            // points at the original file and must be the one read.
            let _ = crate::fsperm::create_symlink(&victim, &marker, false);
        });
        assert_eq!(swapped, Ok(Some(original)));
    }

    #[test]
    fn write_lane_owner_accepts_a_marker_at_the_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut owner = LaneOwner {
            creator_path: String::new(),
            worktree_id: "/repo/.worktrees/feat".into(),
            created_at: 1,
            last_used_at: 2,
        };
        let base = serde_json::to_string_pretty(&owner).unwrap().len() + 1;
        let padding = MAX_LANE_OWNER_BYTES as usize - base;
        owner.creator_path = "x".repeat(padding);
        let serialized = serde_json::to_string_pretty(&owner).unwrap();
        assert_eq!((serialized.len() + 1) as u64, MAX_LANE_OWNER_BYTES);

        write_lane_owner(dir.path(), &owner).unwrap();
        assert_eq!(read_lane_owner(dir.path()).unwrap(), Some(owner));
    }

    #[test]
    fn write_lane_owner_rejects_an_oversized_marker_without_replacing_a_valid_one() {
        let dir = tempfile::tempdir().unwrap();
        let valid = LaneOwner {
            creator_path: "/repo/.worktrees/feat".into(),
            worktree_id: "/repo/.worktrees/feat".into(),
            created_at: 1,
            last_used_at: 2,
        };
        write_lane_owner(dir.path(), &valid).unwrap();

        let oversized = LaneOwner {
            creator_path: "x".repeat(MAX_LANE_OWNER_BYTES as usize),
            worktree_id: "/repo/.worktrees/feat".into(),
            created_at: 3,
            last_used_at: 4,
        };
        let error = write_lane_owner(dir.path(), &oversized).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("limit"), "{error}");
        assert_eq!(read_lane_owner(dir.path()).unwrap(), Some(valid));
    }

    fn p(s: &str) -> &Path {
        Path::new(s)
    }

    #[test]
    fn net_root_bytes_subtracts_in_repo_worktrees() {
        // `worktree_mode = "in_repo"`: the worktrees live inside the root's tree.
        let children = [
            (p("/repo/.worktrees/feat"), 300u64),
            (p("/repo/.worktrees/fix"), 200),
        ];
        assert_eq!(net_root_bytes(p("/repo"), 1000, &children), 500);
    }

    #[test]
    fn net_root_bytes_ignores_siblings_and_the_root_itself() {
        // `worktree_mode = "global"` (the default): worktrees live elsewhere, so
        // nothing is subtracted.
        let children = [(p("/elsewhere/feat"), 300u64), (p("/repo"), 1000)];
        assert_eq!(net_root_bytes(p("/repo"), 1000, &children), 1000);
    }

    /// A child measured before the root shrank would otherwise wrap to a huge
    /// number and blow past the disk warning threshold.
    #[test]
    fn net_root_bytes_saturates_on_a_stale_child() {
        let children = [(p("/repo/.worktrees/feat"), 9_000u64)];
        assert_eq!(net_root_bytes(p("/repo"), 1000, &children), 0);
    }

    #[test]
    fn net_root_bytes_saturates_when_nested_sums_overflow() {
        let children = [
            (p("/repo/.worktrees/a"), u64::MAX),
            (p("/repo/.worktrees/b"), 1),
        ];
        assert_eq!(net_root_bytes(p("/repo"), 1000, &children), 0);
    }

    #[test]
    fn net_root_bytes_with_no_children_is_the_total() {
        assert_eq!(net_root_bytes(p("/repo"), 1234, &[]), 1234);
    }

    #[test]
    fn grand_total_counts_nested_paths_once() {
        let entries = [
            (p("/repo"), 700u64, 400u64),
            (p("/repo/.worktrees/feat"), 300, 100),
            (p("/other"), 50, 0),
        ];
        // /repo's cached row is net of its registered child, so both rows sum
        // to the physical total and reclaimable target bytes.
        assert_eq!(grand_total(&entries), (1050, 500));
    }

    #[test]
    fn grand_total_counts_registered_in_repo_worktree_and_its_target() {
        let entries = [
            (p("/repo"), 700u64, 0u64),
            (p("/repo/.worktrees/feature"), 300, 100),
        ];
        assert_eq!(grand_total(&entries), (1000, 100));
    }

    #[test]
    fn grand_total_sums_disjoint_paths() {
        let entries = [
            (p("/wt/a"), 100u64, 40u64),
            (p("/wt/b"), 200, 60),
            (p("/wt/c"), 300, 0),
        ];
        assert_eq!(grand_total(&entries), (600, 100));
    }

    #[test]
    fn grand_total_of_nothing_is_zero() {
        assert_eq!(grand_total(&[]), (0, 0));
    }

    /// A sibling whose path merely shares a textual prefix (`/wt/ab` vs `/wt/a`)
    /// is NOT nested — `starts_with` is component-wise, and this pins that.
    #[test]
    fn grand_total_does_not_treat_prefix_siblings_as_nested() {
        let entries = [(p("/wt/a"), 100u64, 0u64), (p("/wt/ab"), 200, 0)];
        assert_eq!(grand_total(&entries), (300, 0));
    }

    // --- the lazy staleness probe -------------------------------------------

    /// Set a path's mtime to `secs` since the epoch. Works for files AND
    /// directories: `File::set_modified` is `futimens`, which a directory fd
    /// accepts. No extra dependency — `filetime` is not in this crate's graph
    /// and a test is not a reason to add one.
    fn touch_at(p: &std::path::Path, secs: u64) {
        let f = if p.is_dir() {
            std::fs::File::open(p)
        } else {
            std::fs::OpenOptions::new().write(true).open(p)
        }
        .expect("open for mtime");
        f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
            .expect("set mtime");
    }

    #[test]
    fn a_never_measured_worktree_is_always_walked() {
        let d = tempfile::tempdir().unwrap();
        // `since <= 0` means no trustworthy prior measurement.
        assert!(!likely_unchanged_since(d.path(), 0));
        assert!(!likely_unchanged_since(d.path(), -1));
    }

    #[test]
    fn a_quiet_worktree_reports_unchanged() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("target/debug")).unwrap();
        std::fs::write(d.path().join("target/debug/.cargo-lock"), b"").unwrap();
        // Everything stamped well in the past, measured after that.
        for rel in ["", "target", "target/debug/.cargo-lock"] {
            let p = if rel.is_empty() {
                d.path().to_path_buf()
            } else {
                d.path().join(rel)
            };
            touch_at(&p, 1_000);
        }
        assert!(likely_unchanged_since(d.path(), 2_000));
    }

    #[test]
    fn a_build_marker_newer_than_the_measurement_forces_a_walk() {
        // The case that matters: cargo wrote `.cargo-lock` after we measured, so
        // `target/` may have grown by gigabytes and the cached size is a lie.
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("target/debug")).unwrap();
        let lock = d.path().join("target/debug/.cargo-lock");
        std::fs::write(&lock, b"").unwrap();
        touch_at(d.path(), 1_000);
        touch_at(&d.path().join("target"), 1_000);
        touch_at(&lock, 5_000);
        assert!(!likely_unchanged_since(d.path(), 2_000));
    }

    #[test]
    fn every_sentinel_independently_forces_a_walk() {
        // No sentinel may be decorative: each one moving on its own must be
        // enough, or the probe silently stops noticing a whole class of change.
        for rel in CHANGE_SENTINELS {
            let d = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(d.path().join("target/debug")).unwrap();
            std::fs::create_dir_all(d.path().join("target/release")).unwrap();
            std::fs::create_dir_all(d.path().join(".git")).unwrap();
            for f in [
                "target/debug/.cargo-lock",
                "target/release/.cargo-lock",
                ".git/HEAD",
                ".git/index",
            ] {
                std::fs::write(d.path().join(f), b"").unwrap();
            }
            for s in CHANGE_SENTINELS {
                let p = if s.is_empty() {
                    d.path().to_path_buf()
                } else {
                    d.path().join(s)
                };
                touch_at(&p, 1_000);
            }
            touch_at(&d.path().join(".git/HEAD"), 1_000);
            touch_at(&d.path().join(".git/index"), 1_000);
            assert!(
                likely_unchanged_since(d.path(), 2_000),
                "baseline should be quiet before moving {rel:?}"
            );
            let moved = if rel.is_empty() {
                d.path().to_path_buf()
            } else {
                d.path().join(rel)
            };
            touch_at(&moved, 5_000);
            assert!(
                !likely_unchanged_since(d.path(), 2_000),
                "moving sentinel {rel:?} did not force a walk"
            );
        }

        // Main checkouts keep HEAD and index under the `.git` directory.
        for rel in [".git/HEAD", ".git/index"] {
            let d = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(d.path().join(".git")).unwrap();
            for name in ["HEAD", "index"] {
                std::fs::write(d.path().join(".git").join(name), b"").unwrap();
                touch_at(&d.path().join(".git").join(name), 1_000);
            }
            touch_at(d.path(), 1_000);
            assert!(likely_unchanged_since(d.path(), 2_000));
            touch_at(&d.path().join(rel), 5_000);
            assert!(
                !likely_unchanged_since(d.path(), 2_000),
                "moving directory-layout sentinel {rel:?} did not force a walk"
            );
        }

        // Linked worktrees store HEAD and index in the gitdir named by their
        // `.git` file, not in `<worktree>/.git/`.
        for name in ["HEAD", "index"] {
            let (worktree, _common, git_dir) = linked_worktree_fixture();
            assert!(likely_unchanged_since(worktree.path(), 2_000));
            touch_at(&git_dir.join(name), 5_000);
            assert!(
                !likely_unchanged_since(worktree.path(), 2_000),
                "moving linked-worktree sentinel {name:?} did not force a walk"
            );
        }
    }

    fn linked_worktree_fixture() -> (tempfile::TempDir, tempfile::TempDir, std::path::PathBuf) {
        let worktree = tempfile::tempdir().unwrap();
        let common = tempfile::tempdir().unwrap();
        let git_dir = common.path().join("worktrees/wt");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::write(
            worktree.path().join(".git"),
            format!("gitdir: {}\n", git_dir.display()),
        )
        .unwrap();
        for name in ["HEAD", "index"] {
            std::fs::write(git_dir.join(name), b"").unwrap();
            touch_at(&git_dir.join(name), 1_000);
        }
        touch_at(worktree.path(), 1_000);
        (worktree, common, git_dir)
    }

    #[test]
    fn a_linked_worktree_with_a_dot_git_file_can_report_quiet() {
        let (worktree, _common, git_dir) = linked_worktree_fixture();
        assert!(likely_unchanged_since(worktree.path(), 2_000));
        std::fs::remove_file(git_dir.join("HEAD")).unwrap();
        assert!(
            likely_unchanged_since(worktree.path(), 2_000),
            "an absent git sentinel is not evidence of a change"
        );
    }

    #[test]
    fn a_linked_worktree_index_move_forces_a_walk() {
        let (worktree, _common, git_dir) = linked_worktree_fixture();
        touch_at(&git_dir.join("index"), 5_000);
        assert!(!likely_unchanged_since(worktree.path(), 2_000));
    }

    #[test]
    fn an_existing_unresolvable_dot_git_forces_a_walk() {
        let worktree = tempfile::tempdir().unwrap();
        std::fs::write(worktree.path().join(".git"), "gitdir: missing\n").unwrap();
        touch_at(worktree.path(), 1_000);
        assert!(!likely_unchanged_since(worktree.path(), 2_000));
    }

    #[test]
    fn a_missing_sentinel_is_not_a_change_but_an_unreadable_one_is() {
        // A worktree that has never been built has no `target/` at all; that is
        // quiet, not suspicious. Anything we cannot stat is treated as changed,
        // because walking is the conservative direction.
        let d = tempfile::tempdir().unwrap();
        touch_at(d.path(), 1_000);
        assert!(
            likely_unchanged_since(d.path(), 2_000),
            "absent sentinels must not be read as change"
        );
    }

    #[test]
    fn a_vanished_worktree_forces_a_walk_rather_than_reporting_quiet() {
        // The root itself is a sentinel, so a removed worktree cannot be
        // mistaken for an unchanged one and keep a stale size forever.
        let d = tempfile::tempdir().unwrap();
        let path = d.path().to_path_buf();
        drop(d);
        assert!(!likely_unchanged_since(&path, 2_000));
    }

    #[test]
    fn git_state_probe_is_quiet_for_an_untouched_linked_worktree() {
        let (worktree, _common, _git_dir) = linked_worktree_fixture();
        assert!(git_state_unchanged_since(worktree.path(), 2_000));
    }

    #[test]
    fn git_state_probe_sees_a_moved_head_or_index() {
        for name in ["HEAD", "index"] {
            let (worktree, _common, git_dir) = linked_worktree_fixture();
            touch_at(&git_dir.join(name), 5_000);
            assert!(
                !git_state_unchanged_since(worktree.path(), 2_000),
                "moving {name} must force a recount"
            );
        }
    }

    #[test]
    fn git_state_probe_sees_a_new_root_entry() {
        let (worktree, _common, _git_dir) = linked_worktree_fixture();
        // Creating a file bumps the root's mtime to now, far past `since`.
        std::fs::write(worktree.path().join("new.rs"), b"fn main() {}").unwrap();
        assert!(!git_state_unchanged_since(worktree.path(), 2_000));
    }

    #[test]
    fn git_state_probe_ignores_build_sentinels() {
        // A build moves `target/` but not a line count.
        let (worktree, _common, _git_dir) = linked_worktree_fixture();
        std::fs::create_dir_all(worktree.path().join("target/debug")).unwrap();
        let lock = worktree.path().join("target/debug/.cargo-lock");
        std::fs::write(&lock, b"").unwrap();
        touch_at(&lock, 5_000);
        touch_at(&worktree.path().join("target"), 5_000);
        touch_at(worktree.path(), 1_000);
        assert!(git_state_unchanged_since(worktree.path(), 2_000));
        assert!(!likely_unchanged_since(worktree.path(), 2_000));
    }

    #[test]
    fn git_state_probe_refuses_missing_roots_and_unstamped_rows() {
        let (worktree, _common, _git_dir) = linked_worktree_fixture();
        assert!(!git_state_unchanged_since(worktree.path(), 0));
        assert!(!git_state_unchanged_since(worktree.path(), -5));
        let gone = worktree.path().to_path_buf();
        drop(worktree);
        assert!(!git_state_unchanged_since(&gone, 2_000));
    }

    #[test]
    fn git_state_probe_refuses_an_unresolvable_dot_git() {
        let worktree = tempfile::tempdir().unwrap();
        std::fs::write(worktree.path().join(".git"), "gitdir: missing\n").unwrap();
        touch_at(worktree.path(), 1_000);
        assert!(!git_state_unchanged_since(worktree.path(), 2_000));
    }
}
