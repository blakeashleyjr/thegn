//! Read-time branch observations for registered worktrees. Registry branch
//! values are creation metadata; only this Git-backed snapshot is authoritative.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use thegn_core::models::WorktreeRow;
use thegn_svc::git::{GitBackend, WorktreeHead, WorktreeInfo};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BranchObservation {
    Branch(String),
    Detached,
    Unborn,
    Unavailable,
}

impl BranchObservation {
    pub(crate) fn branch(&self) -> Option<&str> {
        match self {
            Self::Branch(branch) => Some(branch),
            Self::Detached | Self::Unborn | Self::Unavailable => None,
        }
    }

    pub(crate) fn display_branch<'a>(&'a self, fallback: &'a str) -> Option<&'a str> {
        match self {
            Self::Branch(branch) => Some(branch),
            Self::Detached | Self::Unborn => None,
            Self::Unavailable => (!fallback.is_empty()).then_some(fallback),
        }
    }
}

/// Lexical normalisation only: drop `.` and resolve `..` without touching the
/// filesystem (so it can never hang on a dead network mount).
fn lexical_path(path: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for component in Path::new(path).components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn head_observation(head: &WorktreeHead) -> BranchObservation {
    match head {
        WorktreeHead::Branch(branch) => BranchObservation::Branch(branch.clone()),
        WorktreeHead::Detached => BranchObservation::Detached,
        WorktreeHead::Unborn => BranchObservation::Unborn,
    }
}

/// Map a `current_branch` answer (`"HEAD"`/empty = detached) to an observation.
fn from_branch_name(branch: &str) -> BranchObservation {
    if branch == "HEAD" || branch.is_empty() {
        BranchObservation::Detached
    } else {
        BranchObservation::Branch(branch.to_string())
    }
}

/// Join a `git worktree list` snapshot onto registry rows. Paths match by
/// exact string or lexical form first; only rows still unmatched fall back to
/// a canonical (symlink-resolving) comparison, so the steady state never
/// touches the filesystem per entry. Rows are local by contract.
pub(crate) fn join_snapshot(
    rows: &[WorktreeRow],
    git_worktrees: &[WorktreeInfo],
) -> HashMap<String, BranchObservation> {
    let by_path: HashMap<PathBuf, BranchObservation> = git_worktrees
        .iter()
        .map(|wt| (lexical_path(&wt.path), head_observation(&wt.head)))
        .collect();
    let mut canonical: Option<HashMap<PathBuf, BranchObservation>> = None;
    rows.iter()
        .map(|row| {
            let observed = by_path
                .get(&lexical_path(&row.worktree))
                .cloned()
                .or_else(|| {
                    let canon = canonical.get_or_insert_with(|| {
                        git_worktrees
                            .iter()
                            .filter_map(|wt| {
                                Some((
                                    std::fs::canonicalize(&wt.path).ok()?,
                                    head_observation(&wt.head),
                                ))
                            })
                            .collect()
                    });
                    canon
                        .get(&std::fs::canonicalize(&row.worktree).ok()?)
                        .cloned()
                })
                .unwrap_or(BranchObservation::Unavailable);
            (row.worktree.clone(), observed)
        })
        .collect()
}

/// How a remote row (ssh / provider sandbox) may be read.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteRead {
    /// Hydration and other ambient paths: only through an already-live bridge.
    /// Never spawn ssh / provider exec, never wake a suspended sandbox.
    BridgedOnly,
    /// An explicit user command: one live read per row is acceptable.
    Live,
}

fn remote_observation(
    git: &(impl GitBackend + ?Sized),
    loc: &thegn_core::remote::GitLoc,
    policy: RemoteRead,
) -> BranchObservation {
    if policy == RemoteRead::BridgedOnly && thegn_svc::bridge::for_loc(loc).is_none() {
        return BranchObservation::Unavailable;
    }
    git.current_branch(loc)
        .ok()
        .map(|branch| from_branch_name(&branch))
        .unwrap_or(BranchObservation::Unavailable)
}

/// Spawn-free observation for ambient paths (hydration, the merged-PR sweep).
///
/// Per row: the branch the glyph scan already cached (`cached`, tiered by TTL
/// with an active-worktree floor), else an in-process gix read of a local HEAD
/// (no subprocess), else, for a remote row, a read through a live bridge only,
/// else `Unavailable`. The steady state therefore does no git subprocess, no
/// ssh, and no DB open per row.
pub(crate) fn observe_rows_cheap(
    rows: &[WorktreeRow],
    cached: impl Fn(&str) -> Option<String>,
) -> HashMap<String, BranchObservation> {
    // The read engine is config-selected (gix by default); never construct
    // one here — see the justfile `GixGit::new()` guard.
    let git = crate::git_handle::get();
    observe_rows_cheap_in(
        head_read_cache(),
        HEAD_READ_TTL,
        rows,
        cached,
        &*git,
        |loc| git.current_branch(loc),
    )
}

/// Hydration's sidebar projection must not turn every registered row into a
/// Git read. Use only observations already produced by a scoped glyph scan;
/// absent entries stay `Unavailable`, allowing `display_branch` to use the
/// registry label without presenting it as a verified branch.
pub(crate) fn observe_rows_cached(
    rows: &[WorktreeRow],
    cached: impl Fn(&str) -> Option<String>,
) -> HashMap<String, BranchObservation> {
    rows.iter()
        .map(|row| {
            let observation = cached(&row.worktree)
                .as_deref()
                .map(from_branch_name)
                .unwrap_or(BranchObservation::Unavailable);
            (row.worktree.clone(), observation)
        })
        .collect()
}

/// How long an in-process HEAD read is trusted. Rows reach the gix read only
/// when the glyph cache has no entry (a workspace not visited this session, or
/// a glyph read that errored), and each read is a repository open (~0.2-1 ms
/// of CPU plus a dozen file reads) repeated on every 5 s idle hydration. A
/// minute bounds that to ~1/12 of the ticks; staleness is bounded by the TTL
/// and by `invalidate_head_reads`, which the ref-move signal
/// (`crate::branch_cache::invalidate_all`) calls.
pub(crate) const HEAD_READ_TTL: Duration = Duration::from_secs(60);

/// Hard bound on the map; new misses are not admitted while it is full.
const HEAD_READ_CAP: usize = 4096;

/// Path-keyed memo of local `current_branch` answers, including failures and
/// detached/unborn results so a broken row does not re-read every tick.
///
/// `clear` bumps a generation; a read started before a clear is not stored
/// after it, so a ref move racing an in-flight hydration read cannot leave the
/// pre-move answer memoised for a whole TTL.
#[derive(Default)]
struct HeadReadState {
    map: HashMap<String, (BranchObservation, Instant)>,
    puts_since_prune: usize,
    prune_after: usize,
    generation: u64,
}

#[derive(Default)]
pub(crate) struct HeadReadCache {
    state: Mutex<HeadReadState>,
}

impl HeadReadCache {
    fn get(&self, path: &str, ttl: Duration) -> Option<BranchObservation> {
        let state = self.state.lock().unwrap();
        state
            .map
            .get(path)
            .filter(|(_, at)| at.elapsed() < ttl)
            .map(|(obs, _)| obs.clone())
    }

    /// The generation a read must quote to [`Self::put`]; take it before the read.
    fn generation(&self) -> u64 {
        self.state.lock().unwrap().generation
    }

    fn put(&self, path: &str, obs: BranchObservation, ttl: Duration, read_generation: u64) {
        let mut state = self.state.lock().unwrap();
        if state.generation != read_generation {
            // Invalidated while this read was in flight: the answer may predate it.
            return;
        }
        let exists = state.map.contains_key(path);
        if !exists {
            state.puts_since_prune = state.puts_since_prune.saturating_add(1);
        }
        if !exists && state.map.len() >= 64 && state.puts_since_prune >= state.prune_after.max(64) {
            // Prune at geometrically growing intervals, not on every insert.
            // At capacity, reject new misses rather than evicting live rows
            // that a fixed-order scan has not reached yet.
            state.map.retain(|_, (_, at)| at.elapsed() < ttl);
            state.puts_since_prune = 0;
            state.prune_after = if state.map.len() >= HEAD_READ_CAP {
                HEAD_READ_CAP
            } else {
                state.map.len().max(64)
            };
        }
        if exists || state.map.len() < HEAD_READ_CAP {
            state.map.insert(path.to_string(), (obs, Instant::now()));
        }
    }

    pub(crate) fn clear(&self) {
        let mut state = self.state.lock().unwrap();
        state.map.clear();
        state.puts_since_prune = 0;
        state.prune_after = 0;
        state.generation = state.generation.wrapping_add(1);
    }
}

fn head_read_cache() -> &'static HeadReadCache {
    static CACHE: OnceLock<HeadReadCache> = OnceLock::new();
    CACHE.get_or_init(HeadReadCache::default)
}

/// Drop every memoised HEAD read (a ref moved). No I/O.
pub(crate) fn invalidate_head_reads() {
    head_read_cache().clear();
}

fn observe_rows_cheap_in(
    memo: &HeadReadCache,
    ttl: Duration,
    rows: &[WorktreeRow],
    cached: impl Fn(&str) -> Option<String>,
    gix: &(impl GitBackend + ?Sized),
    read_local: impl Fn(&thegn_core::remote::GitLoc) -> anyhow::Result<String>,
) -> HashMap<String, BranchObservation> {
    rows.iter()
        .map(|row| {
            let loc = thegn_core::remote::GitLoc::from_db(&row.worktree, Some(&row.location));
            let observed = if let Some(branch) = cached(&row.worktree) {
                from_branch_name(&branch)
            } else if loc.is_remote() {
                remote_observation(gix, &loc, RemoteRead::BridgedOnly)
            } else if let Some(hit) = memo.get(&row.worktree, ttl) {
                hit
            } else {
                let generation = memo.generation();
                let obs = read_local(&loc)
                    .ok()
                    .map(|branch| from_branch_name(&branch))
                    .unwrap_or(BranchObservation::Unavailable);
                memo.put(&row.worktree, obs.clone(), ttl, generation);
                obs
            };
            (row.worktree.clone(), observed)
        })
        .collect()
}

/// Where `observe_rows` reads one row's branch from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowSource {
    /// The host checkout at `row.worktree`.
    Local,
    /// Through the row's ssh / provider location.
    Remote,
}

/// A provider row whose host path is an existing git checkout is read locally:
/// for provider worktrees the local checkout is the branch's source of truth
/// (the sandbox is a mirror; pull-back writes the local branch), and a remote
/// read needs the vendor CLI (D14). Ssh rows, and provider rows with no local
/// checkout, keep the remote read.
fn row_source(row: &WorktreeRow, loc: &thegn_core::remote::GitLoc) -> RowSource {
    match loc {
        thegn_core::remote::GitLoc::Local(_) => RowSource::Local,
        thegn_core::remote::GitLoc::Provider { .. } if has_local_checkout(&row.worktree) => {
            RowSource::Local
        }
        thegn_core::remote::GitLoc::Provider { .. } | thegn_core::remote::GitLoc::Remote { .. } => {
            RowSource::Remote
        }
    }
}

/// `path/.git` exists (a linked worktree's file or a clone's directory).
fn has_local_checkout(path: &str) -> bool {
    !path.is_empty() && Path::new(path).join(".git").exists()
}

/// Take one Git worktree-list snapshot per local repository and read remote
/// rows per `remote`. For explicit commands / control calls, never the
/// hydration tick (see `observe_rows_cheap`).
pub(crate) fn observe_rows(
    git: &(impl GitBackend + ?Sized),
    rows: &[WorktreeRow],
    remote: RemoteRead,
) -> HashMap<String, BranchObservation> {
    let mut observations = HashMap::new();
    let mut local_by_root: HashMap<String, Vec<WorktreeRow>> = HashMap::new();
    // Provider rows read from their host checkout; a checkout the repository's
    // worktree list does not name (a standalone clone) is read directly.
    let mut provider_local: Vec<String> = Vec::new();
    for row in rows {
        let loc = thegn_core::remote::GitLoc::from_db(&row.worktree, Some(&row.location));
        match row_source(row, &loc) {
            RowSource::Remote => {
                observations.insert(row.worktree.clone(), remote_observation(git, &loc, remote));
            }
            RowSource::Local => {
                if loc.is_remote() {
                    provider_local.push(row.worktree.clone());
                }
                local_by_root
                    .entry(row.repo_root.clone())
                    .or_default()
                    .push(row.clone());
            }
        }
    }
    let observations = observe_local_roots(git, local_by_root, observations);
    reread_provider_checkouts(git, &provider_local, observations)
}

/// Read each provider row's host checkout directly where the snapshot join
/// left it unavailable.
fn reread_provider_checkouts(
    git: &(impl GitBackend + ?Sized),
    provider_local: &[String],
    mut observations: HashMap<String, BranchObservation>,
) -> HashMap<String, BranchObservation> {
    for worktree in provider_local {
        if observations.get(worktree) == Some(&BranchObservation::Unavailable) {
            let loc = thegn_core::remote::GitLoc::Local(PathBuf::from(worktree));
            let observed = git
                .current_branch(&loc)
                .ok()
                .map(|branch| from_branch_name(&branch))
                .unwrap_or(BranchObservation::Unavailable);
            observations.insert(worktree.clone(), observed);
        }
    }
    observations
}

fn observe_local_roots(
    git: &(impl GitBackend + ?Sized),
    local_by_root: HashMap<String, Vec<WorktreeRow>>,
    mut observations: HashMap<String, BranchObservation>,
) -> HashMap<String, BranchObservation> {
    for (root, repo_rows) in local_by_root {
        if root.is_empty() {
            observations.extend(
                repo_rows
                    .into_iter()
                    .map(|row| (row.worktree, BranchObservation::Unavailable)),
            );
            continue;
        }
        match git.worktrees(Path::new(&root)) {
            Ok(snapshot) => observations.extend(join_snapshot(&repo_rows, &snapshot)),
            Err(_) => observations.extend(
                repo_rows
                    .into_iter()
                    .map(|row| (row.worktree, BranchObservation::Unavailable)),
            ),
        }
    }
    observations
}

/// Resolve one worktree's branch for command context. Failure, detached HEAD,
/// or unborn HEAD intentionally yields no branch; the registry is not fallback
/// authority for agent or dispatch context.
pub(crate) fn current_branch(path: &Path) -> Option<String> {
    let loc = thegn_core::remote::GitLoc::for_worktree(path);
    let branch = crate::git_handle::get().current_branch(&loc).ok()?;
    (!branch.is_empty() && branch != "HEAD").then_some(branch)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(path: &str, branch: &str) -> WorktreeRow {
        WorktreeRow {
            worktree: path.into(),
            branch: branch.into(),
            agent: String::new(),
            created_at: 0,
            repo_root: "/repo".into(),
            tab_name: String::new(),
            session_name: String::new(),
            location: String::new(),
            position: 0,
            sandbox_backend: None,
            observed_backend: None,
            folder_id: None,
            env_name: None,
            sandbox_profile: None,
        }
    }

    #[test]
    fn snapshot_matches_paths_and_never_stale_branch_names() {
        let rows = vec![
            row("/repo/wt-a", "collision"),
            row("/repo/wt-b", "collision"),
        ];
        let snapshot = vec![
            WorktreeInfo {
                path: "/repo/wt-a".into(),
                head: WorktreeHead::Branch("feature/a".into()),
            },
            WorktreeInfo {
                path: "/repo/wt-b".into(),
                head: WorktreeHead::Branch("feature/b".into()),
            },
        ];
        let joined = join_snapshot(&rows, &snapshot);
        assert_eq!(
            joined["/repo/wt-a"],
            BranchObservation::Branch("feature/a".into())
        );
        assert_eq!(
            joined["/repo/wt-b"],
            BranchObservation::Branch("feature/b".into())
        );
    }

    #[test]
    fn snapshot_preserves_detached_unborn_and_missing_states() {
        let rows = vec![
            row("/repo/detached", "old"),
            row("/repo/unborn", "old"),
            row("/repo/deleted", "old"),
        ];
        let snapshot = vec![
            WorktreeInfo {
                path: "/repo/detached".into(),
                head: WorktreeHead::Detached,
            },
            WorktreeInfo {
                path: "/repo/unborn".into(),
                head: WorktreeHead::Unborn,
            },
        ];
        let joined = join_snapshot(&rows, &snapshot);
        assert_eq!(joined["/repo/detached"], BranchObservation::Detached);
        assert_eq!(joined["/repo/unborn"], BranchObservation::Unborn);
        assert_eq!(joined["/repo/deleted"], BranchObservation::Unavailable);
        assert_eq!(
            BranchObservation::Unavailable.display_branch("cached"),
            Some("cached")
        );
        assert_eq!(BranchObservation::Detached.display_branch("cached"), None);
        assert_eq!(BranchObservation::Unborn.display_branch("cached"), None);
    }

    // `Command::status` is a blocking child wait, disallowed so it can never
    // reach the render/input loop. A `#[cfg(test)]` fixture building a throwaway
    // repo is the sanctioned off-loop case.
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture: blocking git in a temp repo, never on the event loop"
    )]
    #[test]
    fn external_checkout_reconciles_against_git_worktree_list() {
        let temp = tempfile::TempDir::new().unwrap();
        let repo = temp.path().join("repo");
        let linked = temp.path().join("linked");
        std::fs::create_dir_all(&repo).unwrap();
        // `git_cmd` scrubs GIT_DIR/GIT_WORK_TREE/GIT_INDEX_FILE, so this stays
        // in the temp repo even when run under an exporting git hook.
        let git = |dir: &Path, args: &[&str]| {
            let status = thegn_core::util::git_cmd(dir).args(args).status().unwrap();
            assert!(status.success(), "git {:?} failed", args);
        };
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "Test"]);
        git(&repo, &["config", "user.email", "test@example.invalid"]);
        std::fs::write(repo.join("file"), "initial\n").unwrap();
        git(&repo, &["add", "file"]);
        git(
            &repo,
            &["-c", "commit.gpgsign=false", "commit", "-m", "initial"],
        );
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "created",
                linked.to_str().unwrap(),
            ],
        );
        git(&linked, &["checkout", "-q", "-b", "outside-change"]);
        let row = row(linked.to_str().unwrap(), "created");
        let snapshot = thegn_svc::git::CliGit.worktrees(&repo).unwrap();
        let joined = join_snapshot(std::slice::from_ref(&row), &snapshot);
        assert_eq!(
            joined[linked.to_str().unwrap()],
            BranchObservation::Branch("outside-change".into()),
            "the registry's creation-time branch must not survive an external checkout",
        );
        // The cheap (hydration) observer agrees, with no git subprocess.
        let before = thegn_svc::git::git_spawn_count();
        let cheap = observe_rows_cheap(std::slice::from_ref(&row), |_| None);
        assert_eq!(
            cheap[linked.to_str().unwrap()],
            BranchObservation::Branch("outside-change".into()),
        );
        assert_eq!(thegn_svc::git::git_spawn_count(), before);
    }

    #[test]
    fn cheap_observation_prefers_the_glyph_cache_and_never_execs_remote() {
        let mut local = row("/definitely/not/on/disk", "registry");
        local.location = String::new();
        let mut remote = row("/srv/wt", "registry");
        remote.location = thegn_core::remote::GitLoc::remote_db_string(
            "nonexistent.invalid",
            22,
            false,
            "/srv/wt",
        );
        let cached = observe_rows_cheap(&[local.clone(), remote.clone()], |p| {
            (p == "/definitely/not/on/disk").then(|| "from-cache".to_string())
        });
        assert_eq!(
            cached["/definitely/not/on/disk"],
            BranchObservation::Branch("from-cache".into())
        );
        // No cache entry, no bridge: Unavailable, not an ssh exec.
        assert_eq!(cached["/srv/wt"], BranchObservation::Unavailable);
        // A cached "HEAD" is a detached checkout.
        let detached = observe_rows_cheap(&[local], |_| Some("HEAD".into()));
        assert_eq!(
            detached["/definitely/not/on/disk"],
            BranchObservation::Detached
        );
    }

    #[test]
    fn cached_hydration_observation_keeps_uncached_rows_unavailable() {
        let rows: Vec<_> = (0..1000)
            .map(|index| row(&format!("/repo/wt-{index}"), "registry"))
            .collect();
        let observations = observe_rows_cached(&rows, |path| {
            (path == "/repo/wt-10").then(|| "cached-feature".to_string())
        });
        assert_eq!(
            observations["/repo/wt-10"],
            BranchObservation::Branch("cached-feature".into())
        );
        assert_eq!(
            observations["/repo/wt-11"],
            BranchObservation::Unavailable,
            "an absent cached observation is not a verified registry branch"
        );
    }

    #[test]
    fn head_read_is_memoised_within_ttl_and_reread_after() {
        use std::cell::Cell;
        let memo = HeadReadCache::default();
        let gix = crate::git_handle::get();
        let rows = [row("/not/on/disk", "registry")];
        let reads = Cell::new(0);
        let read = |_: &thegn_core::remote::GitLoc| {
            reads.set(reads.get() + 1);
            Ok("feature/x".to_string())
        };
        let ttl = Duration::from_secs(60);
        let a = observe_rows_cheap_in(&memo, ttl, &rows, |_| None, &*gix, read);
        let b = observe_rows_cheap_in(&memo, ttl, &rows, |_| None, &*gix, read);
        assert_eq!(a, b);
        assert_eq!(reads.get(), 1, "second observation inside the TTL re-read");
        // An expired entry re-reads.
        observe_rows_cheap_in(&memo, Duration::ZERO, &rows, |_| None, &*gix, read);
        assert_eq!(reads.get(), 2);
        // Invalidation re-reads.
        memo.clear();
        observe_rows_cheap_in(&memo, ttl, &rows, |_| None, &*gix, read);
        assert_eq!(reads.get(), 3);
    }

    #[test]
    fn head_read_cache_stays_bounded_without_evicting_live_rows() {
        let memo = HeadReadCache::default();
        let ttl = Duration::from_secs(60);
        for index in 0..(HEAD_READ_CAP + 256) {
            memo.put(
                &format!("/repo/wt-{index}"),
                BranchObservation::Branch(format!("branch-{index}")),
                ttl,
                0,
            );
        }

        let state = memo.state.lock().unwrap();
        assert!(state.map.len() <= HEAD_READ_CAP);
        assert!(
            !state
                .map
                .contains_key(&format!("/repo/wt-{}", HEAD_READ_CAP + 255)),
            "new misses should not displace live observations at capacity"
        );
        assert!(
            state
                .map
                .contains_key(&format!("/repo/wt-{}", HEAD_READ_CAP - 1)),
            "live observations should remain cached at capacity"
        );
    }

    #[test]
    fn head_read_cache_reuses_live_rows_on_a_second_fixed_order_scan() {
        use std::cell::Cell;

        let memo = HeadReadCache::default();
        let ttl = Duration::from_secs(60);
        let gix = crate::git_handle::get();
        let rows: Vec<_> = (0..(HEAD_READ_CAP + 256))
            .map(|index| row(&format!("/repo/wt-{index}"), "registry"))
            .collect();
        let reads = Cell::new(0);
        let read = |_: &thegn_core::remote::GitLoc| {
            reads.set(reads.get() + 1);
            Ok("feature/x".to_string())
        };

        let first = observe_rows_cheap_in(&memo, ttl, &rows, |_| None, &*gix, read);
        assert_eq!(first.len(), HEAD_READ_CAP + 256);
        assert_eq!(reads.get(), HEAD_READ_CAP + 256);

        let second = observe_rows_cheap_in(&memo, ttl, &rows, |_| None, &*gix, read);
        assert_eq!(second, first);
        assert_eq!(
            reads.get(),
            (HEAD_READ_CAP + 256) + 256,
            "the second scan should reuse every live cached observation"
        );
        assert!(memo.state.lock().unwrap().map.len() <= HEAD_READ_CAP);
    }

    #[test]
    fn head_read_racing_an_invalidation_is_not_memoised() {
        use std::cell::Cell;
        let memo = HeadReadCache::default();
        let gix = crate::git_handle::get();
        let rows = [row("/not/on/disk", "registry")];
        let reads = Cell::new(0);
        // The ref moves (invalidation) while the first read is in flight.
        let read = |_: &thegn_core::remote::GitLoc| {
            reads.set(reads.get() + 1);
            if reads.get() == 1 {
                memo.clear();
                return Ok("before-move".to_string());
            }
            Ok("after-move".to_string())
        };
        let ttl = Duration::from_secs(60);
        observe_rows_cheap_in(&memo, ttl, &rows, |_| None, &*gix, read);
        let next = observe_rows_cheap_in(&memo, ttl, &rows, |_| None, &*gix, read);
        assert_eq!(
            next["/not/on/disk"],
            BranchObservation::Branch("after-move".into()),
            "a pre-invalidation read must not survive the invalidation"
        );
        assert_eq!(reads.get(), 2);
    }

    fn provider_location() -> String {
        thegn_core::remote::GitLoc::provider_db_string(
            &["fly".into(), "ssh".into(), "--".into()],
            "/workspace",
        )
    }

    // Blocking git in a throwaway repo: the sanctioned off-loop test case.
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture: blocking git in a temp repo, never on the event loop"
    )]
    fn init_checkout(dir: &Path, branch: &str) {
        let git = |args: &[&str]| {
            let status = thegn_core::util::git_cmd(dir).args(args).status().unwrap();
            assert!(status.success(), "git {:?} failed", args);
        };
        git(&["init", "-q", "-b", branch]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.invalid"]);
        std::fs::write(dir.join("file"), "initial\n").unwrap();
        git(&["add", "file"]);
        git(&[
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "-m",
            "initial",
        ]);
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture: initialize an unborn repository off the event loop"
    )]
    fn init_unborn_checkout(dir: &Path) {
        let status = thegn_core::util::git_cmd(dir)
            .args(["init", "-q", "-b", "main"])
            .status()
            .unwrap();
        assert!(status.success(), "git init failed");
    }

    #[test]
    fn cheap_observation_does_not_publish_an_unborn_symbolic_head() {
        let temp = tempfile::TempDir::new().unwrap();
        init_unborn_checkout(temp.path());
        let path = temp.path().to_str().unwrap();
        let rows = [row(path, "main")];
        let git = crate::git_handle::get();
        let memo = HeadReadCache::default();

        let observed = observe_rows_cheap_in(
            &memo,
            HEAD_READ_TTL,
            &rows,
            |_| None,
            &*git,
            |loc| git.current_branch(loc),
        );

        assert_eq!(observed[path], BranchObservation::Unavailable);
    }

    #[test]
    fn provider_row_with_a_local_checkout_is_observed_locally() {
        let temp = tempfile::TempDir::new().unwrap();
        let checkout = temp.path().join("wt");
        std::fs::create_dir_all(&checkout).unwrap();
        init_checkout(&checkout, "lane/feature");
        let path = checkout.to_str().unwrap();
        let mut provider = row(path, "registry");
        provider.repo_root = path.into();
        provider.location = provider_location();
        let loc = thegn_core::remote::GitLoc::from_db(path, Some(&provider.location));
        assert!(
            loc.is_remote(),
            "the fixture must carry a provider location"
        );
        assert_eq!(row_source(&provider, &loc), RowSource::Local);
        let observed = observe_rows(
            &thegn_svc::git::CliGit,
            std::slice::from_ref(&provider),
            RemoteRead::Live,
        );
        assert_eq!(
            observed[path],
            BranchObservation::Branch("lane/feature".into())
        );
        // A repo root whose worktree list does not name the checkout still
        // reads the branch from the checkout itself.
        provider.repo_root = "/definitely/not/a/repo".into();
        let observed = observe_rows(
            &thegn_svc::git::CliGit,
            std::slice::from_ref(&provider),
            RemoteRead::Live,
        );
        assert_eq!(
            observed[path],
            BranchObservation::Branch("lane/feature".into())
        );
    }

    #[test]
    fn provider_row_without_a_local_checkout_stays_remote() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("not-a-checkout");
        std::fs::create_dir_all(&path).unwrap();
        let path = path.to_str().unwrap();
        let mut provider = row(path, "registry");
        provider.location = provider_location();
        let loc = thegn_core::remote::GitLoc::from_db(path, Some(&provider.location));
        assert_eq!(row_source(&provider, &loc), RowSource::Remote);
        let mut missing = row("/definitely/not/on/disk", "registry");
        missing.location = provider_location();
        let loc = thegn_core::remote::GitLoc::from_db(&missing.worktree, Some(&missing.location));
        assert_eq!(row_source(&missing, &loc), RowSource::Remote);
    }

    #[test]
    fn ssh_row_stays_remote_even_with_a_local_checkout() {
        let temp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(temp.path().join(".git")).unwrap();
        let path = temp.path().to_str().unwrap();
        let mut ssh = row(path, "registry");
        ssh.location =
            thegn_core::remote::GitLoc::remote_db_string("nonexistent.invalid", 22, false, path);
        let loc = thegn_core::remote::GitLoc::from_db(path, Some(&ssh.location));
        assert_eq!(row_source(&ssh, &loc), RowSource::Remote);
        let local = row(path, "registry");
        let loc = thegn_core::remote::GitLoc::from_db(path, Some(&local.location));
        assert_eq!(row_source(&local, &loc), RowSource::Local);
    }

    #[test]
    fn failed_reads_are_memoised_too() {
        use std::cell::Cell;
        let memo = HeadReadCache::default();
        let gix = crate::git_handle::get();
        let rows = [row("/not/on/disk", "registry")];
        let reads = Cell::new(0);
        let read = |_: &thegn_core::remote::GitLoc| {
            reads.set(reads.get() + 1);
            Err(anyhow::anyhow!("broken"))
        };
        let ttl = Duration::from_secs(60);
        for _ in 0..3 {
            let got = observe_rows_cheap_in(&memo, ttl, &rows, |_| None, &*gix, read);
            assert_eq!(got["/not/on/disk"], BranchObservation::Unavailable);
        }
        assert_eq!(reads.get(), 1);
    }
}
