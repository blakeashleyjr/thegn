//! Lifecycle policy for reclaiming worktree `target/` dirs.
//!
//! `[disk] auto_clean_on_merge` / `clean_on_pr_closed` cover *completion* — a
//! PR that merged or closed. They do not cover the dominant failure mode, which
//! is **abandonment**: a worktree nobody opened a PR for, or one the work
//! drifted away from, quietly holding several GiB of build output forever.
//!
//! Two rules close that worktree-level gap, and both are pure functions of
//! already-measured facts so the decision can be unit-tested without touching a
//! filesystem:
//!
//! * **Idle TTL** ([`Policy::idle_days`]) — a worktree with no file touched
//!   anywhere in it (source *or* `target/`) for N days has its `target/`
//!   reclaimed. This is housekeeping, so it is deliberately timid: a worktree
//!   with uncommitted work is exempt, because a cold rebuild is a poor thank-you
//!   for work that is still in flight.
//! * **Low-disk eviction** ([`Policy::on_low_disk`]) — when the filesystem
//!   crosses the `[stats] disk_free_critical` line, evict least-recently-touched
//!   `target/` dirs until the planned free-space target of `disk_free_warn` plus
//!   [`LOW_DISK_OVERSHOOT_PCT`] is reached, bounded by eligible candidates. This
//!   is a pressure response, so it is decisive: uncommitted work does not exempt
//!   a worktree, only genuine recency does ([`LOW_DISK_MIN_IDLE_SECS`]).
//!
//! Rebasing the pressure rule on **free space** rather than an absolute GiB
//! figure is deliberate. An absolute total (`warn_threshold_gb`) is permanently
//! tripped on a machine that runs many worktrees — a threshold that is always
//! red carries no information, and one that always *acted* would delete
//! artifacts on an otherwise-roomy disk. Free percentage adapts to the disk and
//! stays silent while there is room.
//!
//! A separate generation rule limits accumulation inside an active `target/`:
//! it requires an age floor and keeps the two newest touched fingerprint
//! footprints per package and unit kind. This is a retention invariant, not an oracle
//! for whether Cargo will use an artifact in a future build, and it makes no
//! bound on the resulting rebuild cost.
//!
//! **The worktree-level trade-off, stated plainly:** an unexpected cold rebuild
//! costs an agent mid-task real wall-clock. Its guards keep cleanup away from a
//! worktree anyone is using — the active one, one with a running build, one
//! touched recently — and the idle default is set far enough out (two weeks)
//! that tripping it means the worktree was abandoned, not paused. Generation
//! pruning has the narrower retention guarantee documented above.

/// A worktree the reclaimer may consider, as measured by the background disk
/// scan. Everything here is already known to the caller — nothing in this module
/// stats a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// Worktree path (the reclaim acts on `<path>/target`).
    pub path: String,
    /// Bytes currently held by `<path>/target`.
    pub target_bytes: u64,
    /// Seconds since the newest mtime anywhere in the worktree — the last time
    /// anyone edited a file or a build wrote an artifact.
    pub idle_secs: u64,
    /// The worktree the user is looking at. Never reclaimed, at any pressure.
    pub active: bool,
    /// A thegn-spawned build/test is running here. Never reclaimed.
    pub building: bool,
    /// `git status --porcelain` is non-empty. Exempt from the idle rule only.
    pub dirty: bool,
    /// This worktree still carries an unclosed pipeline dispatch row — work a
    /// supervisor has not yet verified. Never reclaimed, at any pressure: the
    /// artifact may be committed but the reviewing stage has still to build.
    pub awaiting_verification: bool,
    /// Seconds since thegn last reclaimed this worktree's `target/`, or `None`
    /// if it never has. Drives the [`RECLAIM_COOLDOWN_SECS`] hysteresis.
    pub reclaimed_secs_ago: Option<u64>,
}

/// The configured reclaim rules. Mirrors the `[disk]` keys plus the two
/// `[stats]` free-space thresholds it reuses, so no ninth number has to be
/// invented for the pressure rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    /// `[disk] idle_clean_days`. 0 disables the idle rule.
    pub idle_days: u32,
    /// `[disk] reclaim_on_low_disk`.
    pub on_low_disk: bool,
    /// `[stats] disk_free_warn` — eviction stops once free % reaches this
    /// plus [`LOW_DISK_OVERSHOOT_PCT`].
    pub free_warn_pct: u8,
    /// `[stats] disk_free_critical` — eviction starts at or below this.
    pub free_critical_pct: u8,
}

/// Filesystem headroom for the worktrees, from one `statvfs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pressure {
    /// Free space as a percentage of the total (0–100).
    pub free_pct: u8,
    /// Total bytes on the filesystem.
    pub total_bytes: u64,
    /// Bytes available to an unprivileged user.
    pub free_bytes: u64,
}

/// Why a `target/` was picked. Carried through to the notification so the next
/// attach can explain the cold rebuild rather than looking like a bug.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// No file touched anywhere in the worktree for this many whole days.
    Idle { days: u64 },
    /// Free space was at or below the critical line.
    LowDisk { free_pct: u8 },
}

impl Reason {
    /// One-line explanation for the `disk_cleaned` notification / CLI line.
    pub fn note(&self) -> String {
        match self {
            Reason::Idle { days } => format!("idle {days}d"),
            Reason::LowDisk { free_pct } => format!("low disk ({free_pct}% free)"),
        }
    }
}

/// One decided reclaim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reclaim {
    /// Worktree whose `target/` to clean.
    pub path: String,
    /// Bytes expected back (the measured `target/` size).
    pub bytes: u64,
    /// Which rule fired.
    pub reason: Reason,
}

/// One Cargo fingerprint generation and its measured, host-resolved footprint.
/// `package_name` comes from the fingerprint directory name; `generation_id`
/// is that directory's opaque suffix and is never interpreted by the policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generation {
    pub package_name: String,
    pub generation_id: String,
    pub newest_mtime_secs: u64,
    pub bytes: u64,
}

/// Configured age floor for pruning generation footprints; the policy applies
/// the shorter of this value and the three-day safety floor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GenerationPolicy {
    pub min_age_secs: u64,
}

/// Number of newest Cargo generations retained for every package and unit kind.
pub const GENERATION_KEEP_NEWEST: usize = 2;

const GENERATION_SAFETY_FLOOR_SECS: u64 = 3 * 86_400;

/// One hook log directly inside a worktree-slug directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookLog {
    pub name: String,
    pub mtime_secs: u64,
}

/// Choose hook logs to remove: expired files are always removed, then the
/// newest `keep_newest` remaining files are retained. Equal mtimes sort by
/// ascending filename for a stable policy result.
pub fn plan_hook_log_prune(
    logs: &[HookLog],
    keep_newest: usize,
    max_age_secs: u64,
    now_secs: u64,
) -> Vec<String> {
    let mut young: Vec<_> = logs
        .iter()
        .filter(|log| now_secs.saturating_sub(log.mtime_secs) <= max_age_secs)
        .collect();
    young.sort_by(|a, b| b.mtime_secs.cmp(&a.mtime_secs).then(a.name.cmp(&b.name)));
    let retained: std::collections::BTreeSet<_> = young
        .iter()
        .take(keep_newest)
        .map(|log| log.name.as_str())
        .collect();
    let mut remove: Vec<_> = logs
        .iter()
        .filter(|log| !retained.contains(log.name.as_str()))
        .map(|log| log.name.clone())
        .collect();
    remove.sort();
    remove
}

/// Earliest time an old generation might meet the age floor. `None` means all
/// packages have at most [`GENERATION_KEEP_NEWEST`] generations, so no age
/// passage alone can make a prune possible. The configured age is capped at a
/// three-day safety floor, matching [`plan_generations`].
pub fn generation_recheck_after(inventory: &[Generation], policy: GenerationPolicy) -> Option<u64> {
    let age_floor = policy.min_age_secs.min(GENERATION_SAFETY_FLOOR_SECS);
    generation_groups(inventory)
        .into_values()
        .filter_map(|mut generations| {
            sort_generations_newest_first(&mut generations);
            generations
                .into_iter()
                .skip(GENERATION_KEEP_NEWEST)
                .map(|generation| generation.newest_mtime_secs)
                .min()
                .map(|mtime| mtime.saturating_add(age_floor))
        })
        .min()
}

/// A selected generation footprint. The host resolves these identifiers back
/// to the already-enumerated paths; this policy never performs I/O.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerationEviction {
    pub package_name: String,
    pub generation_id: String,
    pub bytes: u64,
}

/// Select old generations while preserving the [`GENERATION_KEEP_NEWEST`]
/// most recently touched footprints for every package and unit kind. Equal mtimes
/// retain lexically greatest IDs, giving a stable newest choice when
/// timestamps have only second precision. Duplicate package/ID rows are
/// ignored after their first occurrence. Generations beyond the retained set
/// use the shorter of the configured age and the three-day safety floor.
pub fn plan_generations(
    inventory: &[Generation],
    policy: GenerationPolicy,
    now_secs: u64,
) -> Vec<GenerationEviction> {
    let age_floor = policy.min_age_secs.min(GENERATION_SAFETY_FLOOR_SECS);
    let mut evictions: Vec<_> = generation_groups(inventory)
        .into_values()
        .flat_map(|mut generations| {
            sort_generations_newest_first(&mut generations);
            generations
                .into_iter()
                .skip(GENERATION_KEEP_NEWEST)
                .filter(|generation| {
                    now_secs.saturating_sub(generation.newest_mtime_secs) >= age_floor
                })
                .map(|generation| GenerationEviction {
                    package_name: generation.package_name.clone(),
                    generation_id: generation.generation_id.clone(),
                    bytes: generation.bytes,
                })
                .collect::<Vec<_>>()
        })
        .collect();
    evictions.sort_by(|a, b| {
        a.package_name
            .cmp(&b.package_name)
            .then(a.generation_id.cmp(&b.generation_id))
    });
    evictions
}

fn generation_groups(
    inventory: &[Generation],
) -> std::collections::BTreeMap<&str, Vec<&Generation>> {
    use std::collections::{BTreeMap, BTreeSet};

    let mut groups = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for generation in inventory {
        if seen.insert((
            generation.package_name.as_str(),
            generation.generation_id.as_str(),
        )) {
            groups
                .entry(generation.package_name.as_str())
                .or_insert_with(Vec::new)
                .push(generation);
        }
    }
    groups
}

fn sort_generations_newest_first(generations: &mut [&Generation]) {
    generations.sort_by(|a, b| {
        b.newest_mtime_secs
            .cmp(&a.newest_mtime_secs)
            .then(b.generation_id.cmp(&a.generation_id))
    });
}

/// A Cargo output (`deps/` file, `incremental/` or `build/` directory) whose
/// 16-hex unit hash names no live `.fingerprint/` record. Cargo rebuilds any
/// unit whose fingerprint is gone, so such an artifact can never be reused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Orphan {
    pub hash: String,
    pub mtime_secs: u64,
    pub bytes: u64,
}

/// Whether `stem` ends in `-<16 lowercase hex>` (Cargo's unit-hash suffix),
/// returning that hash. A bare hash with no name before the dash is rejected.
pub fn cargo_unit_hash(stem: &str) -> Option<&str> {
    let (name, hash) = stem.rsplit_once('-')?;
    (!name.is_empty()
        && hash.len() == 16
        && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
    .then_some(hash)
}

/// Indices of orphan artifacts old enough to remove: at least the generation
/// age floor (the shorter of `min_age_secs` and the three-day safety floor
/// [`plan_generations`] uses). A future mtime counts as age zero.
pub fn plan_orphan_artifacts(entries: &[Orphan], now_secs: u64, min_age_secs: u64) -> Vec<usize> {
    let age_floor = min_age_secs.min(GENERATION_SAFETY_FLOOR_SECS);
    entries
        .iter()
        .enumerate()
        .filter(|(_, orphan)| now_secs.saturating_sub(orphan.mtime_secs) >= age_floor)
        .map(|(index, _)| index)
        .collect()
}

/// Earliest time a still-young orphan meets the age floor, or `None` when
/// every orphan is already removable (or there are none). Lets the host's
/// no-op memo wake up for an orphan that ages in without any new build.
pub fn orphan_recheck_after(entries: &[Orphan], now_secs: u64, min_age_secs: u64) -> Option<u64> {
    let age_floor = min_age_secs.min(GENERATION_SAFETY_FLOOR_SECS);
    entries
        .iter()
        .filter(|orphan| now_secs.saturating_sub(orphan.mtime_secs) < age_floor)
        .map(|orphan| orphan.mtime_secs.saturating_add(age_floor))
        .min()
}

/// One `target/.thegn-live-build-*` staging directory left by `just live`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveBuild {
    /// Newest mtime anywhere in the stage tree.
    pub newest_mtime_secs: u64,
    /// Another process holds one of the stage's locks (a build in flight).
    pub lock_held: bool,
}

/// Indices of live-build stages to remove: untouched for at least `idle_days`
/// and not locked. `idle_days == 0` turns the rule off, matching
/// `[disk] idle_clean_days`.
pub fn plan_stale_live_builds(entries: &[LiveBuild], now_secs: u64, idle_days: u32) -> Vec<usize> {
    if idle_days == 0 {
        return Vec::new();
    }
    let threshold = u64::from(idle_days).saturating_mul(86_400);
    entries
        .iter()
        .enumerate()
        .filter(|(_, stage)| {
            !stage.lock_held && now_secs.saturating_sub(stage.newest_mtime_secs) >= threshold
        })
        .map(|(index, _)| index)
        .collect()
}

/// Below this a `target/` is not worth a cold rebuild: an empty or barely-warm
/// build tree buys nothing and the reclaim is pure downside. 256 MiB is roughly
/// "one crate graph's dependencies have not even finished compiling yet".
pub const MIN_RECLAIM_BYTES: u64 = 256 * 1024 * 1024;

/// Even under disk pressure, a worktree touched inside this window is left
/// alone: it is almost certainly an agent mid-task, which is exactly the cost
/// this policy exists not to impose.
pub const LOW_DISK_MIN_IDLE_SECS: u64 = 60 * 60;

/// Hysteresis, half one: a worktree reclaimed inside this window is not
/// reclaimed again.
///
/// Without it the pressure rule and a build loop form an oscillator. Reclaiming
/// `target/` makes a worktree look *maximally* idle-and-large the moment its
/// next build repopulates it, so on a disk that stays near the critical line the
/// same worktree is chosen round after round: delete 20 GiB, rebuild 20 GiB,
/// delete it again — pure I/O with no net space gained, which is precisely the
/// thrash observed on 2026-08-29. Six hours is longer than any single warm
/// rebuild, so a worktree gets to finish being useful before it is a candidate
/// again.
pub const RECLAIM_COOLDOWN_SECS: u64 = 6 * 60 * 60;

/// Hysteresis, half two: evict past the warn line by this many points rather
/// than stopping exactly on it.
///
/// Stopping at `free_warn_pct` leaves the filesystem one build away from
/// critical, so the next round trips the rule again. Overshooting buys a margin
/// that a normal build cycle cannot immediately erase, which turns a
/// permanently-firing rule into one that fires, fixes, and goes quiet.
pub const LOW_DISK_OVERSHOOT_PCT: u8 = 5;

/// Seconds a worktree must be untouched before the idle rule may fire, or
/// `None` when the rule is off. Exposed so a caller can defer the (relatively
/// expensive) `git status` dirtiness probe to the few candidates that could
/// possibly qualify.
pub fn idle_threshold_secs(policy: &Policy) -> Option<u64> {
    (policy.idle_days > 0).then(|| u64::from(policy.idle_days) * 86_400)
}

/// Bytes that must be freed to bring `free_pct` back up to `warn_pct`.
/// Saturating and zero when already above the line.
pub fn need_bytes(pressure: &Pressure, warn_pct: u8) -> u64 {
    let want = pressure
        .total_bytes
        .saturating_mul(u64::from(warn_pct))
        .saturating_div(100);
    want.saturating_sub(pressure.free_bytes)
}

/// Whether a candidate may ever be reclaimed automatically, under any rule.
///
/// The two additions beyond "not in use and worth the rebuild" are hysteresis
/// ([`RECLAIM_COOLDOWN_SECS`]) and the unverified-work exemption: a worktree
/// whose pipeline row nobody has closed is still live work, even though no
/// process is running in it — reclaiming it imposes a cold rebuild on the very
/// next stage.
fn eligible(c: &Candidate) -> bool {
    !c.active
        && !c.building
        && !c.awaiting_verification
        && c.target_bytes >= MIN_RECLAIM_BYTES
        && c.reclaimed_secs_ago
            .is_none_or(|s| s >= RECLAIM_COOLDOWN_SECS)
}

/// Decide which `target/` dirs to reclaim.
///
/// Idle matches come first (they are unconditional housekeeping); low-disk
/// evictions are then appended, least-recently-touched first, only as far as
/// [`need_bytes`] requires and only when [`Pressure::free_pct`] is at or below
/// [`Policy::free_critical_pct`]. The result is deterministic — ties break on
/// path — so the whole decision is testable as data.
pub fn plan(candidates: &[Candidate], policy: &Policy, pressure: Option<Pressure>) -> Vec<Reclaim> {
    let mut out: Vec<Reclaim> = Vec::new();

    if let Some(threshold) = idle_threshold_secs(policy) {
        let mut idle: Vec<&Candidate> = candidates
            .iter()
            .filter(|c| eligible(c) && !c.dirty && c.idle_secs >= threshold)
            .collect();
        idle.sort_by(|a, b| b.idle_secs.cmp(&a.idle_secs).then(a.path.cmp(&b.path)));
        out.extend(idle.into_iter().map(|c| Reclaim {
            path: c.path.clone(),
            bytes: c.target_bytes,
            reason: Reason::Idle {
                days: c.idle_secs / 86_400,
            },
        }));
    }

    let Some(p) = pressure else {
        return out;
    };
    if !policy.on_low_disk || p.free_pct > policy.free_critical_pct {
        return out;
    }

    // How much more is needed once the idle matches above are counted. The
    // target is the warn line PLUS the overshoot, so the rule buys a margin
    // instead of parking the disk one build below critical (see
    // `LOW_DISK_OVERSHOOT_PCT`).
    let already: u64 = out.iter().map(|r| r.bytes).sum();
    let target_pct = policy.free_warn_pct.saturating_add(LOW_DISK_OVERSHOOT_PCT);
    let mut need = need_bytes(&p, target_pct).saturating_sub(already);
    if need == 0 {
        return out;
    }

    let mut rest: Vec<&Candidate> = candidates
        .iter()
        .filter(|c| {
            eligible(c)
                && c.idle_secs >= LOW_DISK_MIN_IDLE_SECS
                && !out.iter().any(|r| r.path == c.path)
        })
        .collect();
    // Least recently touched first — the LRU eviction order.
    rest.sort_by(|a, b| b.idle_secs.cmp(&a.idle_secs).then(a.path.cmp(&b.path)));
    for c in rest {
        out.push(Reclaim {
            path: c.path.clone(),
            bytes: c.target_bytes,
            reason: Reason::LowDisk {
                free_pct: p.free_pct,
            },
        });
        need = need.saturating_sub(c.target_bytes);
        if need == 0 {
            break;
        }
    }
    out
}

/// One machine's candidates with that machine's own free space.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostCandidates {
    /// Worktrees whose `target/` lives on this host.
    pub candidates: Vec<Candidate>,
    /// Free space on this host; `None` disables its pressure rule.
    pub pressure: Option<Pressure>,
}

/// [`plan`] for several hosts, one result per input host in the same order.
/// Hosts share no filesystem, so pressure on one never evicts from another and
/// bytes freed on one never count towards another's target.
pub fn plan_hosts(hosts: &[HostCandidates], policy: &Policy) -> Vec<Vec<Reclaim>> {
    hosts
        .iter()
        .map(|host| plan(&host.candidates, policy, host.pressure))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;
    const DAY: u64 = 86_400;

    fn cand(path: &str, gib: u64, idle_days: u64) -> Candidate {
        Candidate {
            path: path.into(),
            target_bytes: gib * GIB,
            idle_secs: idle_days * DAY,
            active: false,
            building: false,
            dirty: false,
            awaiting_verification: false,
            reclaimed_secs_ago: None,
        }
    }

    fn policy() -> Policy {
        Policy {
            idle_days: 14,
            on_low_disk: true,
            free_warn_pct: 15,
            free_critical_pct: 10,
        }
    }

    /// A 1 TiB filesystem at `free_pct` free.
    fn pressure(free_pct: u8) -> Pressure {
        let total = 1024 * GIB;
        Pressure {
            free_pct,
            total_bytes: total,
            free_bytes: total * u64::from(free_pct) / 100,
        }
    }

    #[test]
    fn a_worktree_awaiting_verification_is_never_reclaimed() {
        // The 2026-08-29 shape: the coder committed and exited, so nothing is
        // running and nothing is dirty — but the row is unclosed and the next
        // stage still has to build here. Reclaiming would impose a cold rebuild
        // on work that is mid-pipeline.
        let mut c = cand("/wt/a", 30, 40);
        c.awaiting_verification = true;
        // Neither rule may touch it: not the idle rule...
        assert!(plan(&[c.clone()], &policy(), None).is_empty());
        // ...nor eviction at genuinely critical pressure.
        assert!(plan(&[c], &policy(), Some(pressure(2))).is_empty());
    }

    #[test]
    fn a_just_reclaimed_worktree_is_not_reclaimed_again() {
        // Hysteresis: without the cooldown, a rebuild repopulates `target/` and
        // the very next round picks the same worktree — delete, rebuild,
        // delete, forever, with no net space gained.
        let mut c = cand("/wt/a", 30, 40);
        c.reclaimed_secs_ago = Some(RECLAIM_COOLDOWN_SECS - 1);
        assert!(
            plan(&[c.clone()], &policy(), Some(pressure(2))).is_empty(),
            "inside the cooldown the worktree must be left alone"
        );
        // Once the cooldown has elapsed it is a candidate again.
        c.reclaimed_secs_ago = Some(RECLAIM_COOLDOWN_SECS);
        assert_eq!(plan(&[c], &policy(), Some(pressure(2))).len(), 1);
    }

    #[test]
    fn eviction_overshoots_the_warn_line_so_the_rule_stops_firing() {
        // At 9% free on a 1 TiB disk, stopping exactly at warn (15%) frees
        // ~61 GiB and leaves the disk one build from critical. The overshoot
        // target (15 + 5 = 20%) asks for ~113 GiB instead, so the round buys a
        // margin. Two 64 GiB candidates make the difference observable: the
        // warn-only target is satisfied by one, the overshoot target needs both.
        let cands = [cand("/wt/a", 64, 30), cand("/wt/b", 64, 20)];
        let mut p = policy();
        p.idle_days = 0; // isolate the pressure rule
        let picked = plan(&cands, &p, Some(pressure(9)));
        assert_eq!(
            picked.len(),
            2,
            "overshoot must keep evicting past the warn line: {picked:?}"
        );
        assert!(need_bytes(&pressure(9), 15) < need_bytes(&pressure(9), 20));
    }

    #[test]
    fn idle_threshold_is_none_when_the_rule_is_off() {
        let mut p = policy();
        assert_eq!(idle_threshold_secs(&p), Some(14 * DAY));
        p.idle_days = 0;
        assert_eq!(idle_threshold_secs(&p), None);
    }

    #[test]
    fn an_abandoned_worktree_is_reclaimed_and_a_fresh_one_is_not() {
        let cands = vec![cand("/wt/stale", 16, 30), cand("/wt/fresh", 16, 1)];
        let got = plan(&cands, &policy(), None);
        assert_eq!(
            got,
            vec![Reclaim {
                path: "/wt/stale".into(),
                bytes: 16 * GIB,
                reason: Reason::Idle { days: 30 },
            }]
        );
    }

    #[test]
    fn the_idle_rule_is_off_at_zero_days() {
        let mut p = policy();
        p.idle_days = 0;
        assert!(plan(&[cand("/wt/ancient", 16, 400)], &p, None).is_empty());
    }

    #[test]
    fn active_building_and_dirty_worktrees_survive_the_idle_rule() {
        let mut active = cand("/wt/active", 16, 30);
        active.active = true;
        let mut building = cand("/wt/building", 16, 30);
        building.building = true;
        let mut dirty = cand("/wt/dirty", 16, 30);
        dirty.dirty = true;
        let cands = vec![active, building, dirty];
        assert!(plan(&cands, &policy(), None).is_empty());
    }

    #[test]
    fn active_worktree_survives_low_disk_whole_target_reclaim() {
        let mut active = cand("/wt/active", 16, 30);
        active.active = true;
        assert!(plan(&[active], &policy(), Some(pressure(2))).is_empty());
    }

    #[test]
    fn a_tiny_target_is_not_worth_a_cold_rebuild() {
        let mut small = cand("/wt/small", 0, 90);
        small.target_bytes = MIN_RECLAIM_BYTES - 1;
        assert!(plan(&[small], &policy(), None).is_empty());
        // Exactly at the floor it qualifies.
        let mut at = cand("/wt/at", 0, 90);
        at.target_bytes = MIN_RECLAIM_BYTES;
        assert_eq!(plan(&[at], &policy(), None).len(), 1);
    }

    #[test]
    fn idle_matches_come_out_least_recently_touched_first() {
        let cands = vec![
            cand("/wt/b", 1, 20),
            cand("/wt/c", 1, 40),
            cand("/wt/a", 1, 40),
        ];
        let paths: Vec<String> = plan(&cands, &policy(), None)
            .into_iter()
            .map(|r| r.path)
            .collect();
        // 40d before 20d; the 40d tie breaks on path.
        assert_eq!(paths, ["/wt/a", "/wt/c", "/wt/b"]);
    }

    #[test]
    fn need_bytes_is_the_gap_to_the_warn_line_and_saturates_above_it() {
        // 1 TiB at 10% free, warn at 15% ⇒ the gap between the two lines.
        let total = 1024 * GIB;
        assert_eq!(
            need_bytes(&pressure(10), 15),
            total * 15 / 100 - total * 10 / 100
        );
        // Already above the warn line ⇒ nothing needed.
        assert_eq!(need_bytes(&pressure(50), 15), 0);
    }

    #[test]
    fn low_disk_eviction_stays_asleep_above_the_critical_line() {
        // Nothing is idle-eligible, and 40% free is nowhere near critical.
        let cands = vec![cand("/wt/warm", 100, 2)];
        assert!(plan(&cands, &policy(), Some(pressure(40))).is_empty());
    }

    #[test]
    fn low_disk_eviction_takes_lru_targets_until_the_gap_is_covered() {
        // 1 TiB at 8% free, warn 15% + 5% overshoot ⇒ target 20%, so ~123 GiB
        // back rather than the ~72 GiB the bare warn line would ask for. Three
        // 40 GiB targets are needed to clear it; eviction is still LRU-ordered
        // and still stops as soon as the gap is covered.
        let cands = vec![
            cand("/wt/oldest", 40, 5),
            cand("/wt/older", 40, 4),
            cand("/wt/newer", 40, 3),
        ];
        let got = plan(&cands, &policy(), Some(pressure(8)));
        assert_eq!(got.len(), 3, "{got:?}");
        assert_eq!(got[0].path, "/wt/oldest");
        assert_eq!(got[1].path, "/wt/older");
        assert_eq!(got[2].path, "/wt/newer");
        assert!(matches!(got[0].reason, Reason::LowDisk { free_pct: 8 }));
    }

    #[test]
    fn low_disk_eviction_does_not_exempt_dirty_but_does_exempt_the_just_touched() {
        let mut dirty = cand("/wt/dirty", 100, 5);
        dirty.dirty = true;
        let mut just_touched = cand("/wt/hot", 100, 0);
        just_touched.idle_secs = LOW_DISK_MIN_IDLE_SECS - 1;
        let got = plan(&[dirty, just_touched], &policy(), Some(pressure(5)));
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].path, "/wt/dirty");
    }

    #[test]
    fn low_disk_eviction_honours_the_off_switch_and_the_active_guard() {
        let mut p = policy();
        p.on_low_disk = false;
        p.idle_days = 0;
        let cands = vec![cand("/wt/x", 100, 30)];
        assert!(plan(&cands, &p, Some(pressure(2))).is_empty());

        // Back on, but the only candidate is the active worktree.
        p.on_low_disk = true;
        let mut active = cand("/wt/x", 100, 30);
        active.active = true;
        assert!(plan(&[active], &p, Some(pressure(2))).is_empty());
    }

    #[test]
    fn an_idle_match_counts_against_the_pressure_gap_and_is_never_listed_twice() {
        // 1 TiB at 8% free ⇒ ~123 GiB needed to reach the 20% overshoot target.
        // The 128 GiB idle match covers it on its own, so the pressure pass adds
        // nothing — and critically does not list `/wt/stale` a second time.
        let cands = vec![cand("/wt/stale", 128, 30), cand("/wt/warm", 80, 2)];
        let got = plan(&cands, &policy(), Some(pressure(8)));
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].path, "/wt/stale");
        assert!(matches!(got[0].reason, Reason::Idle { .. }));
    }

    #[test]
    fn pressure_on_one_host_evicts_only_that_hosts_targets() {
        let mut p = policy();
        p.idle_days = 0; // isolate the pressure rule
        let roomy = HostCandidates {
            // Older and larger than anything on the full host, so a global LRU
            // would pick it first.
            candidates: vec![cand("/wt/roomy", 200, 60)],
            pressure: Some(pressure(60)),
        };
        let full = HostCandidates {
            candidates: vec![cand("/wt/full-a", 80, 5), cand("/wt/full-b", 80, 4)],
            pressure: Some(pressure(5)),
        };
        let got = plan_hosts(&[roomy, full], &p);
        assert_eq!(got.len(), 2);
        assert!(got[0].is_empty(), "{got:?}");
        let picked: Vec<&str> = got[1].iter().map(|r| r.path.as_str()).collect();
        assert_eq!(picked, ["/wt/full-a", "/wt/full-b"]);
    }

    #[test]
    fn reason_notes_read_as_english() {
        assert_eq!(Reason::Idle { days: 21 }.note(), "idle 21d");
        assert_eq!(Reason::LowDisk { free_pct: 7 }.note(), "low disk (7% free)");
    }

    fn generation(package_name: &str, id: &str, mtime: u64, bytes: u64) -> Generation {
        Generation {
            package_name: package_name.into(),
            generation_id: id.into(),
            newest_mtime_secs: mtime,
            bytes,
        }
    }

    #[test]
    fn generation_policy_keeps_newest_two_per_package_and_respects_age_floor() {
        let inventory = [
            generation("thegn_core", "old", 10, 100),
            generation("thegn_core", "middle", 20, 150),
            generation("thegn_core", "young", 95, 200),
            generation("thegn_core", "newest", 100, 300),
            generation("other", "only", 1, 400),
        ];
        let got = plan_generations(&inventory, GenerationPolicy { min_age_secs: 10 }, 100);
        assert_eq!(
            got,
            vec![
                GenerationEviction {
                    package_name: "thegn_core".into(),
                    generation_id: "middle".into(),
                    bytes: 150
                },
                GenerationEviction {
                    package_name: "thegn_core".into(),
                    generation_id: "old".into(),
                    bytes: 100
                }
            ]
        );
    }

    #[test]
    fn generation_policy_handles_floor_boundary_future_times_ties_and_duplicates() {
        let inventory = [
            generation("pkg", "a", 0, 11),
            generation("pkg", "b", 0, 12),
            generation("pkg", "c", 0, 13),
            generation("pkg", "future", 110, 14),
            generation("pkg", "a", 90, 99), // duplicate identity uses first row
        ];
        let got = plan_generations(
            &inventory,
            GenerationPolicy {
                min_age_secs: 14 * 86_400,
            },
            3 * 86_400,
        );
        assert_eq!(
            got,
            vec![
                GenerationEviction {
                    package_name: "pkg".into(),
                    generation_id: "a".into(),
                    bytes: 11
                },
                GenerationEviction {
                    package_name: "pkg".into(),
                    generation_id: "b".into(),
                    bytes: 12,
                }
            ]
        );
        assert_eq!(got.iter().map(|entry| entry.bytes).sum::<u64>(), 23);
        assert!(plan_generations(&[], GenerationPolicy { min_age_secs: 0 }, 100).is_empty());
        assert!(
            plan_generations(
                &[generation("pkg", "", 0, 1)],
                GenerationPolicy { min_age_secs: 0 },
                100
            )
            .is_empty()
        );
    }

    #[test]
    fn two_generations_are_never_evicted_even_when_they_are_old() {
        let inventory = [
            generation("pkg", "old", 0, 1),
            generation("pkg", "new", 1, 2),
        ];
        assert!(
            plan_generations(&inventory, GenerationPolicy { min_age_secs: 0 }, u64::MAX).is_empty()
        );
    }

    #[test]
    fn hook_log_retention_handles_empty_young_old_and_tied_rows() {
        assert!(plan_hook_log_prune(&[], 2, 10, 100).is_empty());
        let young = [
            HookLog {
                name: "c.log".into(),
                mtime_secs: 99,
            },
            HookLog {
                name: "b.log".into(),
                mtime_secs: 100,
            },
            HookLog {
                name: "a.log".into(),
                mtime_secs: 100,
            },
        ];
        assert!(plan_hook_log_prune(&young, 3, 10, 100).is_empty());
        assert_eq!(
            plan_hook_log_prune(&young, 1, 10, 100),
            vec!["b.log", "c.log"]
        );
        let old = [
            HookLog {
                name: "b.log".into(),
                mtime_secs: 80,
            },
            HookLog {
                name: "a.log".into(),
                mtime_secs: 80,
            },
        ];
        assert_eq!(
            plan_hook_log_prune(&old, 20, 10, 100),
            vec!["a.log", "b.log"]
        );
    }

    #[test]
    fn generation_recheck_uses_oldest_candidate_and_ignores_retained_rows() {
        let policy = GenerationPolicy { min_age_secs: 10 };
        let rows = [
            generation("multi", "a", 20, 1),
            generation("multi", "b", 50, 1),
            generation("multi", "c", 60, 1),
            generation("pair", "a", 0, 1),
            generation("pair", "b", 1, 1),
            generation("single", "only", 0, 1),
        ];
        assert_eq!(generation_recheck_after(&rows, policy), Some(30));
        let four = [
            generation("multi", "a", 20, 1),
            generation("multi", "b", 50, 1),
            generation("multi", "c", 60, 1),
            generation("multi", "d", 10, 1),
        ];
        assert_eq!(generation_recheck_after(&four, policy), Some(20));
        assert_eq!(
            generation_recheck_after(
                &rows[..3],
                GenerationPolicy {
                    min_age_secs: 14 * 86_400,
                }
            ),
            Some(259_220)
        );
        assert_eq!(generation_recheck_after(&rows[3..], policy), None);
        assert_eq!(generation_recheck_after(&[], policy), None);
    }
    fn orphan(mtime_secs: u64) -> Orphan {
        Orphan {
            hash: "0123456789abcdef".into(),
            mtime_secs,
            bytes: 1,
        }
    }

    #[test]
    fn cargo_unit_hash_accepts_only_sixteen_lowercase_hex() {
        assert_eq!(
            cargo_unit_hash("libserde-0123456789abcdef"),
            Some("0123456789abcdef")
        );
        assert_eq!(
            cargo_unit_hash("my-pkg-0123456789abcdef"),
            Some("0123456789abcdef")
        );
        assert_eq!(cargo_unit_hash("pkg-0123456789ABCDEF"), None);
        assert_eq!(cargo_unit_hash("pkg-0123456789abcde"), None);
        assert_eq!(cargo_unit_hash("pkg-0123456789abcdef0"), None);
        assert_eq!(cargo_unit_hash("pkg-0123456789abcdeg"), None);
        assert_eq!(cargo_unit_hash("-0123456789abcdef"), None);
        assert_eq!(cargo_unit_hash("0123456789abcdef"), None);
        assert_eq!(cargo_unit_hash("thegn_core-1x3k9l2q3abc0"), None);
    }

    #[test]
    fn orphan_plan_honours_the_age_floor_boundary_and_future_mtimes() {
        let day = 86_400;
        let now = 10 * day;
        let rows = [
            orphan(now - 3 * day),     // exactly on the safety floor: removed
            orphan(now - 3 * day + 1), // one second short: kept
            orphan(now + 50),          // future mtime: age zero, kept
            orphan(0),                 // ancient: removed
        ];
        // A 14-day config is capped at the three-day safety floor.
        assert_eq!(plan_orphan_artifacts(&rows, now, 14 * day), vec![0, 3]);
        // A shorter configured floor wins.
        assert_eq!(plan_orphan_artifacts(&rows, now, 10), vec![0, 1, 3]);
        assert_eq!(plan_orphan_artifacts(&rows, now, 0), vec![0, 1, 2, 3]);
        assert!(plan_orphan_artifacts(&[], now, day).is_empty());
    }

    #[test]
    fn orphan_recheck_names_the_youngest_wait() {
        let day = 86_400;
        let now = 10 * day;
        let rows = [orphan(now - day), orphan(now - 2 * day), orphan(0)];
        assert_eq!(orphan_recheck_after(&rows, now, 14 * day), Some(now + day));
        assert_eq!(orphan_recheck_after(&rows[2..], now, 14 * day), None);
        assert_eq!(orphan_recheck_after(&[], now, day), None);
        assert_eq!(
            orphan_recheck_after(&[orphan(now + 5)], now, 10),
            Some(now + 15)
        );
    }

    #[test]
    fn stale_live_build_plan_needs_age_and_no_lock() {
        let day = 86_400;
        let now = 100 * day;
        let rows = [
            LiveBuild {
                newest_mtime_secs: now - 14 * day,
                lock_held: false,
            },
            LiveBuild {
                newest_mtime_secs: now - 14 * day + 1,
                lock_held: false,
            },
            LiveBuild {
                newest_mtime_secs: 0,
                lock_held: true,
            },
            LiveBuild {
                newest_mtime_secs: now + 10,
                lock_held: false,
            },
        ];
        assert_eq!(plan_stale_live_builds(&rows, now, 14), vec![0]);
        assert!(plan_stale_live_builds(&rows, now, 0).is_empty());
        assert!(plan_stale_live_builds(&[], now, 14).is_empty());
    }
}
