//! Native (`gix`) line-count diffs — the `--numstat` reads without a subprocess.
//!
//! These are the CLI holdouts that sat *inside* an otherwise-native path:
//! [`super::GixGit`] already served `is_dirty` / `current_branch` / `branches` /
//! `ahead_behind` from gix, but `super::local_glyph_reads` still shelled out
//! twice per sidebar glyph scan, and the diff panel shelled out again per
//! rebuild. On a large repo `git diff --numstat <base>...HEAD` is a merge-base
//! computation plus a whole-tree diff: it measured at ~88% of a core per
//! invocation, ~0.65 spawns/second, and — being subprocess CPU — was invisible
//! to `THEGN_PERF`'s in-process accounting.
//!
//! No new dependency buys this. `gix`'s default features include
//! `basic = ["blob-diff", "revision", "index"]`, so `merge_base()` and the blob
//! line-counter were already compiled into the binary.
//!
//! **Scope.** gix is a read engine here, exactly as it is for the rest of
//! [`super::GixGit`]. Every function returns `Result`, and every caller falls
//! back to [`super::CliGit`] on `Err` — a remote `GitLoc`, a bare repo, a
//! revspec shape we don't model, or any gix error degrades to the previous
//! behavior rather than to a wrong number on screen.

use anyhow::{Context, Result, bail};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime};

use super::DiffEntry;
mod filter_route;
mod status_route;

const WORKTREE_DIFF_MEMO_CAP: usize = 4096;
const WORKTREE_DIFF_RACY_MARGIN: Duration = Duration::from_secs(2);

/// Git's own stat check compares ctime and inode (and device) as well as
/// length and mtime: tools that preserve mtimes (`cp -p`, `rsync -a`,
/// `tar x`) can replace a file with same-size content and an old mtime, which
/// only the change time or inode reveals.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct FileStatSignature {
    len: u64,
    modified: SystemTime,
    /// `(seconds, nanoseconds)` of the inode change time, where available.
    changed: Option<(i64, i64)>,
    /// `(device, inode)`, where available.
    identity: Option<(u64, u64)>,
}

/// The ctime and `(device, inode)` parts of a `FileStatSignature`.
type ChangeAndIdentity = (Option<(i64, i64)>, Option<(u64, u64)>);

fn change_and_identity(metadata: &std::fs::Metadata) -> ChangeAndIdentity {
    let (device, inode, seconds, nanoseconds) =
        crate::plugin::platform::voice_model_identity_metadata(metadata);
    (seconds.zip(nanoseconds), device.zip(inode))
}

fn file_stat_signature(path: &std::path::Path) -> Option<FileStatSignature> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(_) => return None,
    };
    let modified = match metadata.modified() {
        Ok(modified) => modified,
        Err(_) => return None,
    };
    let (changed, identity) = change_and_identity(&metadata);
    Some(FileStatSignature {
        len: metadata.len(),
        modified,
        changed,
        identity,
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct WorktreeDiffMemoKey {
    workdir: std::path::PathBuf,
    path: Vec<u8>,
    old_id: String,
    file: FileStatSignature,
    attributes: Vec<Option<FileStatSignature>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorktreeDiffEnvironment {
    attributes: Option<FileStatSignature>,
    config_and_attributes: Vec<(std::path::PathBuf, Option<FileStatSignature>)>,
}

#[derive(Default)]
struct WorktreeDiffMemo {
    entries: std::collections::HashMap<WorktreeDiffMemoKey, DiffEntry>,
    environments: std::collections::HashMap<std::path::PathBuf, WorktreeDiffEnvironment>,
}

// This signs repository and standard global/system config and attribute files,
// plus nested .gitattributes per memo key. Included config files and unusual
// Git config locations remain unsigned, so edits to those can leave an entry
// stale until its worktree file changes or the memo clears.
static WORKTREE_DIFF_MEMO: LazyLock<Mutex<WorktreeDiffMemo>> =
    LazyLock::new(|| Mutex::new(WorktreeDiffMemo::default()));
static WORKTREE_DIFF_MEMO_HITS: AtomicU64 = AtomicU64::new(0);

/// Number of worktree diff entries served by the memo, for benchmark evidence.
#[doc(hidden)]
pub fn worktree_diff_memo_hits() -> u64 {
    WORKTREE_DIFF_MEMO_HITS.load(Ordering::Relaxed)
}

/// The nested `.gitattributes` signatures one worktree diff has already read,
/// by directory relative to the worktree root.
///
/// Every changed path signs each of its ancestor directories, and changed
/// paths cluster in a few directories, so without this a diff of N paths at
/// depth D made N x D `stat` calls for a handful of distinct files. It lives
/// for one diff only: the next diff stats afresh, which is what lets an edited
/// `.gitattributes` invalidate memoized rows.
#[derive(Default)]
struct AttributeSignatures {
    by_directory: std::collections::HashMap<std::path::PathBuf, Option<FileStatSignature>>,
}

impl AttributeSignatures {
    fn signature(
        &mut self,
        workdir: &std::path::Path,
        directory: &std::path::Path,
    ) -> Option<FileStatSignature> {
        if let Some(known) = self.by_directory.get(directory) {
            return known.clone();
        }
        let signature = file_stat_signature(&workdir.join(directory).join(".gitattributes"));
        self.by_directory
            .insert(directory.to_owned(), signature.clone());
        signature
    }
}

fn worktree_diff_memo_key(
    workdir: &std::path::Path,
    path: &[u8],
    old_id: gix::ObjectId,
    attribute_signatures: &mut AttributeSignatures,
) -> Option<WorktreeDiffMemoKey> {
    let rela = match std::str::from_utf8(path) {
        Ok(rela) => rela,
        Err(_) => return None,
    };
    // A path with no worktree file is never memoized, so stat it before
    // signing its ancestors.
    let file = file_stat_signature(&workdir.join(rela))?;
    let mut attributes = Vec::new();
    let mut parent = std::path::Path::new(rela).parent();
    while let Some(directory) = parent {
        if directory.as_os_str().is_empty() {
            break;
        }
        attributes.push(attribute_signatures.signature(workdir, directory));
        parent = directory.parent();
    }
    Some(WorktreeDiffMemoKey {
        workdir: workdir.to_owned(),
        path: path.to_vec(),
        old_id: old_id.to_string(),
        file,
        attributes,
    })
}

fn expanded_attributes_file(repo: &gix::Repository) -> Option<std::path::PathBuf> {
    // An unreadable or invalid value counts as unset, as before.
    repo.config_snapshot()
        .trusted_path("core.attributesFile")
        .unwrap_or_default()
}

fn worktree_diff_environment(
    repo: &gix::Repository,
    workdir: &std::path::Path,
) -> WorktreeDiffEnvironment {
    WorktreeDiffEnvironment {
        attributes: file_stat_signature(&workdir.join(".gitattributes")),
        config_and_attributes: {
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            let xdg = std::env::var_os("XDG_CONFIG_HOME")
                .map(std::path::PathBuf::from)
                .or_else(|| home.as_ref().map(|home| home.join(".config")));
            let mut paths = vec![
                repo.common_dir().join("config"),
                repo.git_dir().join("config.worktree"),
                repo.common_dir().join("info/attributes"),
            ];
            if let Some(path) = expanded_attributes_file(repo) {
                paths.push(path);
            }
            if let Some(xdg) = xdg {
                paths.push(xdg.join("git/config"));
                paths.push(xdg.join("git/attributes"));
            }
            if let Some(home) = home {
                paths.push(home.join(".gitconfig"));
            }
            paths.push(std::path::PathBuf::from("/etc/gitconfig"));
            paths
                .into_iter()
                .map(|path| {
                    let signature = file_stat_signature(&path);
                    (path, signature)
                })
                .collect()
        },
    }
}

fn invalidate_worktree_diff_memo(workdir: &std::path::Path, environment: WorktreeDiffEnvironment) {
    let Ok(mut memo) = WORKTREE_DIFF_MEMO.lock() else {
        return;
    };
    if memo.environments.get(workdir) != Some(&environment) {
        memo.entries
            .retain(|existing, _| existing.workdir != workdir);
        if memo.environments.len() >= WORKTREE_DIFF_MEMO_CAP {
            memo.environments.clear();
        }
        memo.environments.insert(workdir.to_owned(), environment);
    }
}

fn memoized_worktree_entry(key: &WorktreeDiffMemoKey) -> Option<DiffEntry> {
    let memo = match WORKTREE_DIFF_MEMO.lock() {
        Ok(memo) => memo,
        Err(_) => return None,
    };
    memo.entries.get(key).cloned()
}

fn remember_worktree_entry(key: WorktreeDiffMemoKey, entry: DiffEntry) {
    let Ok(mut memo) = WORKTREE_DIFF_MEMO.lock() else {
        return;
    };
    if memo.entries.len() >= WORKTREE_DIFF_MEMO_CAP {
        memo.entries.clear();
    }
    memo.entries.insert(key, entry);
}

#[derive(Debug)]
pub(crate) struct UnsupportedPath(String);

impl std::fmt::Display for UnsupportedPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unsupported non-UTF-8 git path (hex {})", self.0)
    }
}

impl std::error::Error for UnsupportedPath {}

pub(crate) fn is_unsupported_path(error: &anyhow::Error) -> bool {
    error.downcast_ref::<UnsupportedPath>().is_some()
}

fn unsupported_path(path: &[u8]) -> anyhow::Error {
    anyhow::Error::new(UnsupportedPath(hex_path(path)))
}

/// What a caller's revspec string means for diffing.
///
/// `diff_files` is polymorphic over this: the panel passes `"HEAD"`, the merge
/// banner passes `"HEAD...<ref>"`, and the commit drill passes `"<from>..<to>"`.
/// git's own semantics differ per shape, and conflating them silently reports
/// the wrong lines, so the shape is parsed explicitly and unit-tested.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Spec<'a> {
    /// `a...b` — the *symmetric* form: `merge_base(a, b)` vs `b`. This is the
    /// "what does my branch add" diff, and the expensive one.
    Symmetric { base: &'a str, head: &'a str },
    /// `a..b` — tree(a) vs tree(b).
    Range { from: &'a str, to: &'a str },
    /// A bare rev — tree(rev) vs the **worktree** (staged + unstaged, never
    /// untracked). `git diff <rev>` with no range.
    Worktree { rev: &'a str },
}

/// Parse a revspec into the diff shape it denotes.
///
/// Order matters: `"a...b".split_once("..")` yields `("a", ".b")`, so the
/// three-dot form must be tested first. An empty side means `HEAD`, matching
/// git (`git diff ..b` == `git diff HEAD..b`).
pub(crate) fn parse_spec(s: &str) -> Spec<'_> {
    fn or_head(v: &str) -> &str {
        if v.is_empty() { "HEAD" } else { v }
    }
    if let Some((a, b)) = s.split_once("...") {
        return Spec::Symmetric {
            base: or_head(a),
            head: or_head(b),
        };
    }
    if let Some((a, b)) = s.split_once("..") {
        return Spec::Range {
            from: or_head(a),
            to: or_head(b),
        };
    }
    Spec::Worktree { rev: s }
}

/// A diff resource cache that **reaps** its long-running filter processes when
/// it goes out of scope, on every path including `?` and panic.
///
/// # Why this is RAII and not a call at the end of the function
///
/// A worktree diff runs in `Mode::ToGit`, i.e. it applies the *clean* filter so
/// worktree content can be compared against the stored blob. When a repository
/// — or the user's global config — sets `filter.lfs.process`, gix spawns
/// `git-lfs filter-process` as a long-running driver, a direct child of this
/// process.
///
/// `gix_filter::driver::State`'s own docs are explicit: *"shutdown() must be
/// called to finalize long-running processes. Failing to do so will naturally
/// shut them down by terminating their pipes, but finishing explicitly allows to
/// wait for processes as well."* Without that wait the child is never reaped,
/// and `std::process::Child` does not wait on drop — so each diff leaves a
/// zombie.
///
/// Measured before this existed: **4,408** zombie `git-lfs` processes parented
/// to a single thegn instance after three days, taking the machine's process
/// table to 5,274 entries and making a plain `pgrep` cost 20% of a core.
///
/// Both diff functions below have `?` early-returns between building the cache
/// and finishing, and a failed diff spawns the filter just the same — so a
/// cleanup call at the happy-path exit would leak on precisely the paths that
/// are hardest to notice. Hence `Drop`.
///
/// **The filter is deliberately NOT disabled instead.** That would be cheaper
/// and it would be wrong: without the clean filter, an LFS worktree file's full
/// content is compared against its stored pointer, producing a spurious
/// whole-file diff on every LFS-tracked path.
///
/// `Drop` is the second line of defence, not the first — see
/// `prefer_oneshot_filters`, which stops the long-running process being
/// spawned at all for the driver shape git-lfs actually installs.
struct ReapingCache(gix::diff::blob::Platform);

impl ReapingCache {
    /// The wrapped platform. This is a plain accessor, not `Deref`: the cache is
    /// a long-lived owner whose extra behaviour is the drop-time reap, so
    /// inheriting every platform method by autoderef would hide which calls
    /// cross that boundary.
    fn platform_mut(&mut self) -> &mut gix::diff::blob::Platform {
        &mut self.0
    }
}

/// Route a driver that offers **both** shapes through its one-shot program
/// instead of its long-running `process`, because gix owns the one-shot child's
/// lifetime and leaks the persistent one.
///
/// git-lfs installs all three (`filter.lfs.clean`, `.smudge`, `.process`, with
/// `required = true`), and gix prefers `process` whenever it is set. That
/// preference is what leaks, in two separate places inside gix-filter 0.31:
///
/// * on the happy path the `Client` lives in `driver::State::running` until the
///   state is dropped, and gix's own comment there asserts that *"nothing else
///   needs to be done to clean them up after drop"* — which is false, because
///   the pipes closing makes the child **exit**, not get **waited on**;
/// * on an I/O error `driver::apply::handle_io_err` does
///   `running.remove(process)` and drops the `Client` on the floor, so it never
///   reaches `shutdown()` at all. That path is unreachable from outside gix,
///   which is why `ReapingCache`'s `Drop` alone cannot close this.
///
/// The one-shot path has no such gap: gix keeps the child as
/// `driver.required.then_some((child, command))` and `wait()`s it when the
/// reader hits EOF. So the reroute is only safe for a `required` driver — for a
/// non-required one gix discards the one-shot child unwaited too, which would
/// trade one leak per *diff* for one leak per *blob*.
///
/// Correctness is unchanged: this is exactly what git itself does when a driver
/// configures `clean` but no `process`, and `git-lfs clean` computes the pointer
/// from local content with no network round-trip. What is lost is the protocol's
/// `delay` batching, which matters when filtering a whole checkout and not when
/// diffing the handful of paths that differ from HEAD.
fn prefer_oneshot_filters(cache: &mut gix::diff::blob::Platform) {
    for driver in &mut cache.filter.worktree_filter.options_mut().drivers {
        // Both caches below convert `Mode::ToGit`, so `clean` is the one-shot
        // program that has to exist for the reroute to preserve behaviour.
        if driver.required && driver.clean.is_some() {
            driver.process = None;
        }
    }
}

/// Reroute required filters with both `clean` and `process` configured in the
/// repository snapshot. This runs on every `discover_for_status`/`open()`, so
/// machines with a global `filter.lfs` from `git lfs install` clone and
/// re-resolve the config snapshot on every scan. The status pipeline is built
/// internally by gix, so it cannot use `prefer_oneshot_filters`; updating the
/// snapshot makes that pipeline choose the waited one-shot `clean` path too.
/// Sections gix would ignore as untrusted are rerouted as well, which is
/// harmless.
fn persistent_filter_sections(repo: &gix::Repository) -> Vec<gix::config::file::SectionId> {
    repo.config_snapshot()
        .sections_and_ids_by_name("filter")
        .into_iter()
        .flatten()
        .filter_map(|(section, id)| {
            section.header().subsection_name()?;
            let required = section
                .value("required")
                .map(|value| gix::config::Boolean::try_from(value.as_ref() as &gix::bstr::BStr))
                .transpose()
                .is_ok_and(|value| value.unwrap_or_default().into());
            (required && section.value("clean").is_some() && section.value("process").is_some())
                .then_some(id)
        })
        .collect()
}

fn strip_filter_keys(
    repo: &mut gix::Repository,
    sections: &[gix::config::file::SectionId],
    keys: &[&str],
) {
    let mut snapshot = repo.config_snapshot_mut();
    for id in sections {
        if let Some(mut section) = snapshot.section_mut_by_id(*id) {
            for key in keys {
                while section.remove(key).is_some() {}
            }
        }
    }
    if let Err(error) = snapshot.commit() {
        tracing::debug!(
            target: "thegn::git",
            %error,
            "could not adjust persistent status filters"
        );
    }
}

fn reroute_persistent_filters(repo: &mut gix::Repository) {
    let sections = persistent_filter_sections(repo);
    if !sections.is_empty() {
        strip_filter_keys(repo, &sections, &["process"]);
    }
}

/// Discover a repository with required persistent filters routed through
/// one-shot clean programs, which gix waits for in status walks.
pub(super) fn discover_for_status(path: impl AsRef<std::path::Path>) -> Result<gix::Repository> {
    let mut repo = gix::discover(path).context("gix discover")?;
    reroute_persistent_filters(&mut repo);
    Ok(repo)
}

pub(super) fn routed_status(
    unrouted: gix::Repository,
) -> Result<(gix::Repository, Option<status_route::StatusRoute>)> {
    let sections = persistent_filter_sections(&unrouted);
    if sections.is_empty() {
        return Ok((unrouted, None));
    }
    let workdir = unrouted
        .workdir()
        .context("status route requires a worktree")?
        .to_owned();
    let mut status = unrouted.clone();
    strip_filter_keys(&mut status, &sections, &["process", "clean"]);
    Ok((
        status,
        Some(status_route::StatusRoute::new(unrouted, workdir)),
    ))
}

pub(super) fn discover_for_routed_status(
    path: impl AsRef<std::path::Path>,
) -> Result<(gix::Repository, Option<status_route::StatusRoute>)> {
    let repo = gix::discover(path).context("gix discover")?;
    routed_status(repo)
}

impl Drop for ReapingCache {
    fn drop(&mut self) {
        // `gix::filter::plumbing` is gix's re-export of the `gix-filter` crate
        // (`pub use gix_filter as plumbing`), so this needs no new dependency.
        use gix::filter::plumbing::driver::shutdown::Mode;
        // `shutdown` needs mutable access to the state; take it and leave a
        // fresh one behind while waiting for any running filter processes.
        let mut state = std::mem::take(self.0.filter.worktree_filter.driver_state_mut());
        if let Err(error) = state.shutdown(Mode::WaitForProcesses) {
            // best-effort: the diff itself already succeeded; a filter we could
            // not wait for is worth a line, not a failure.
            tracing::debug!(
                target: "thegn::git",
                %error,
                "could not wait for a diff filter process"
            );
        }
    }
}

/// The only way a diff cache is built here: wrapped so it reaps, and rerouted so
/// there is normally nothing left to reap.
fn new_cache(mut platform: gix::diff::blob::Platform) -> ReapingCache {
    prefer_oneshot_filters(&mut platform);
    ReapingCache(platform)
}

/// Resolve a revspec to its commit's tree.
fn tree_of<'r>(repo: &'r gix::Repository, rev: &str) -> Result<gix::Tree<'r>> {
    let id = repo
        .rev_parse_single(rev)
        .with_context(|| format!("gix rev-parse {rev}"))?;
    id.object()
        .context("gix find object")?
        .peel_to_commit()
        .context("gix peel to commit")?
        .tree()
        .context("gix commit tree")
}

/// Open the repo at `path` with status-safe filters and an object cache sized
/// for repeated commit lookups — gix's `merge_base` docs call this out
/// specifically, and the glyph scan calls it on every refresh.
pub(super) fn open(path: impl AsRef<std::path::Path>) -> Result<gix::Repository> {
    let mut repo = discover_for_status(path)?;
    repo.object_cache_size_if_unset(4 * 1024 * 1024);
    Ok(repo)
}

/// Per-file added/deleted counts for `spec`, as `git diff --numstat` would emit.
///
/// Binary files remain represented with zero line counts (matching numstat's
/// `-`/`-`); errors abort the whole result so the caller can use the CLI.
pub(crate) fn diff_entries(
    path: impl AsRef<std::path::Path>,
    spec: &str,
) -> Result<Vec<DiffEntry>> {
    let repo = open(path)?;
    match parse_spec(spec) {
        Spec::Symmetric { base, head } => {
            let base_id = repo
                .rev_parse_single(base)
                .with_context(|| format!("gix rev-parse {base}"))?;
            let head_id = repo
                .rev_parse_single(head)
                .with_context(|| format!("gix rev-parse {head}"))?;
            let mb = repo
                .merge_base(base_id.detach(), head_id.detach())
                .context("gix merge-base")?
                .context("gix merge-base not found")?;
            let old = repo
                .find_commit(mb.detach())
                .context("gix merge-base commit")?
                .tree()
                .context("gix merge-base tree")?;
            tree_to_tree(&old, &tree_of(&repo, head)?)
        }
        Spec::Range { from, to } => tree_to_tree(&tree_of(&repo, from)?, &tree_of(&repo, to)?),
        Spec::Worktree { rev } => tree_to_worktree(&repo, rev),
    }
}

/// Typed `(added, deleted)` totals for `spec`, without dropping binary or
/// capped observations.
pub(crate) fn totals(
    path: impl AsRef<std::path::Path>,
    spec: &str,
) -> Result<(super::DiffCount, super::DiffCount)> {
    let entries = diff_entries(path, spec)?;
    Ok(super::typed_totals(Ok(&entries)))
}

/// The tree-to-tree case: one gix walk, line-counting each changed blob.
///
/// `track_rewrites(None)` is required, not merely an optimisation — gix's own
/// `Tree::stats()` documents that rename tracking costs time and does not
/// affect line statistics. It also keeps us matching `git diff --numstat`, which
/// reports renames as a delete plus an add unless `-M` is passed, and the CLI
/// path here never passed it.
fn tree_to_tree(old: &gix::Tree<'_>, new: &gix::Tree<'_>) -> Result<Vec<DiffEntry>> {
    let mut cache = new_cache(
        old.repo()
            .diff_resource_cache_for_tree_diff()
            .context("gix diff resource cache")?,
    );
    let mut out: Vec<DiffEntry> = Vec::new();
    let mut changes = old.changes().context("gix tree changes")?;
    changes.options(|o| {
        o.track_rewrites(None);
    });
    let mut path_error = None;
    let _walk_outcome = changes
        .for_each_to_obtain_tree(new, |change| {
            let raw_path = change.location().as_ref();
            let path = match std::str::from_utf8(raw_path) {
                Ok(path) => path.to_owned(),
                Err(_) => {
                    path_error = Some(unsupported_path(raw_path));
                    return Ok(std::ops::ControlFlow::Break(()));
                }
            };
            let mode = change.entry_mode();
            let source_mode = match change {
                gix::object::tree::diff::Change::Modification {
                    previous_entry_mode,
                    ..
                } => previous_entry_mode,
                gix::object::tree::diff::Change::Rewrite {
                    source_entry_mode, ..
                } => source_entry_mode,
                _ => mode,
            };
            // Directory changes are traversal bookkeeping, not numstat rows.
            if mode.is_tree() || source_mode.is_tree() {
                cache.platform_mut().clear_resource_cache_keep_allocation();
                return Ok(std::ops::ControlFlow::Continue(()));
            }
            // Git renders each gitlink side as one `Subproject commit <id>`
            // line: an added gitlink is `1 0`, a removed one `0 1`, a moved
            // one `1 1`. A blob <-> gitlink type change diffs the blob's
            // lines against that one line, which is not modelled here.
            let new_gitlink = mode.kind() == gix::object::tree::EntryKind::Commit;
            let old_gitlink = source_mode.kind() == gix::object::tree::EntryKind::Commit;
            if new_gitlink || old_gitlink {
                let (added, deleted) = match change {
                    gix::object::tree::diff::Change::Addition { .. } => (1, 0),
                    gix::object::tree::diff::Change::Deletion { .. } => (0, 1),
                    _ if new_gitlink && old_gitlink => (1, 1),
                    _ => {
                        path_error = Some(anyhow::anyhow!(
                            "gix tree diff of a blob/gitlink type change requires CLI fallback for path bytes {}",
                            hex_path(raw_path)
                        ));
                        return Ok(std::ops::ControlFlow::Break(()));
                    }
                };
                out.push(DiffEntry {
                    path,
                    added,
                    deleted,
                    binary: false,
                });
                cache.platform_mut().clear_resource_cache_keep_allocation();
                return Ok(std::ops::ControlFlow::Continue(()));
            }
            let mut platform = match path_operation(raw_path, "diff", || {
                change
                    .diff(cache.platform_mut())
                    .map_err(anyhow::Error::from)
            }) {
                Ok(platform) => platform,
                Err(error) => {
                    path_error = Some(error);
                    return Ok(std::ops::ControlFlow::Break(()));
                }
            };
            let counts = match path_operation(raw_path, "line counts", || platform.line_counts()) {
                Ok(counts) => counts,
                Err(error) => {
                    path_error = Some(error);
                    return Ok(std::ops::ControlFlow::Break(()));
                }
            };
            let binary = counts.is_none();
            let (added, deleted) = counts.map(|c| (c.insertions, c.removals)).unwrap_or((0, 0));
            out.push(DiffEntry {
                path,
                added,
                deleted,
                binary,
            });
            cache.platform_mut().clear_resource_cache_keep_allocation();
            Ok(std::ops::ControlFlow::Continue(()))
        })
        .context("gix tree diff")?;
    if let Some(error) = path_error {
        return Err(error);
    }
    Ok(out)
}

/// First-occurrence-order dedup in expected O(N) (hash set, byte-exact keys).
/// The set holds a clone of each key (duplicate storage is accepted: hashing
/// the bytes to a `u64` would need a collision fallback, which is overkill).
fn dedup_in_order<K: std::hash::Hash + Eq + Clone>(items: impl IntoIterator<Item = K>) -> Vec<K> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for k in items {
        if seen.insert(k.clone()) {
            out.push(k);
        }
    }
    out
}

/// The bare-rev case: tree(rev) vs the worktree.
///
/// Only handled natively when `rev` resolves to the same commit as `HEAD` —
/// which is what every caller actually passes. gix's status compares against
/// HEAD and the index, so for any other rev the enumeration would be against
/// the wrong baseline; that case errors out to the CLI fallback rather than
/// reporting confidently wrong numbers.
///
/// Untracked files are excluded (`UntrackedFiles::None`): `git diff <rev>`
/// never counts them, but gix's status finds them via its dirwalk, so leaving
/// the dirwalk on would inflate every count in a worktree with new files.
fn tree_to_worktree(repo: &gix::Repository, rev: &str) -> Result<Vec<DiffEntry>> {
    let diff_started = SystemTime::now();
    let head = repo.head_id().context("gix head id")?;
    let want = repo
        .rev_parse_single(rev)
        .with_context(|| format!("gix rev-parse {rev}"))?;
    if want.detach() != head.detach() {
        bail!("worktree diff against a non-HEAD rev is not handled natively");
    }
    let workdir = repo
        .workdir()
        .context("bare repo has no worktree to diff")?
        .to_owned();

    // gix status can omit a gitlink whose nested repository HEAD moved. When
    // the index contains any gitlink, let Git enumerate the complete worktree
    // diff instead of trusting an incomplete status walk.
    let index = repo.index_or_empty().context("gix worktree diff index")?;
    if index
        .entries()
        .iter()
        .any(|entry| entry.mode.is_submodule())
    {
        bail!("gix worktree diff of a gitlink requires CLI fallback");
    }

    let environment = worktree_diff_environment(repo, &workdir);
    invalidate_worktree_diff_memo(&workdir, environment);
    let old_tree = tree_of(repo, rev)?;

    // `repo` came from `discover_for_status`, whose private config snapshot
    // strips required persistent filters for the status walk. Re-discover for
    // this cache so process drivers remain visible to the owned route below.
    let filter_repo = gix::discover(&workdir).context("gix worktree diff filter repository")?;
    let mut platform = filter_repo
        .diff_resource_cache(
            gix::diff::blob::pipeline::Mode::ToGit,
            gix::diff::blob::pipeline::WorktreeRoots {
                old_root: None,
                new_root: Some(workdir.clone()),
            },
        )
        .context("gix worktree diff resource cache")?;
    let mut route = filter_route::ProcessDrivers::capture(&mut platform);
    let mut cache = new_cache(platform);

    // Enumerate the paths that differ from HEAD — staged and unstaged both,
    // which together are exactly what `git diff HEAD` reports.
    // A path appears once per staged and once per unstaged change; dedup is
    // order-preserving and O(1) per item (a linear `contains` was O(N^2)).
    let (status_repo, mut status_route) = if persistent_filter_sections(&filter_repo).is_empty() {
        (None, None)
    } else {
        let (status_repo, status_route) = routed_status(filter_repo.clone())?;
        (Some(status_repo), status_route)
    };
    let status_source = status_repo.as_ref().map_or(repo, |status_repo| status_repo);
    let iter = status_with_index(
        status_source,
        gix::worktree::IndexPersistedOrInMemory::Persisted(index.clone()),
    )
    .context("gix status")?
    // Like `tree_to_tree`: `git diff --numstat --no-renames` reports a
    // rename as delete + add, so HEAD-vs-index must not pair them.
    .tree_index_track_renames(gix::status::tree_index::TrackRenames::Disabled)
    .untracked_files(gix::status::UntrackedFiles::None)
    .into_iter(None)
    .context("gix status iter")?;
    let mut status_paths: Vec<gix::bstr::BString> = Vec::new();
    for item in iter {
        let item = item.context("gix status item")?;
        if !status_route
            .as_mut()
            .map_or(Ok(true), |route| route.keep(&item))?
        {
            continue;
        }
        if let Some(p) = item.location().to_owned().into() {
            let p: gix::bstr::BString = p;
            status_paths.push(p);
        }
    }
    let paths = dedup_in_order(status_paths);

    let mut out: Vec<DiffEntry> = Vec::new();
    let mut attribute_signatures = AttributeSignatures::default();
    for rela in paths {
        let path = std::str::from_utf8(rela.as_ref())
            .map_err(|_| unsupported_path(rela.as_ref()))?
            .to_owned();
        // The HEAD side: the blob recorded in the tree. A path missing from the
        // tree is an add, which `set_resource` models as a null id.
        // `BString` → `Path` explicitly: `as_ref()` is ambiguous between
        // `AsRef<BStr>` and `AsRef<[u8]>`, and git paths are bytes on unix.
        let rela_path = gix::path::from_bstr(rela.as_ref() as &gix::bstr::BStr)
            .context("convert gix status path")?;
        let (old_id, old_kind) = match path_operation(rela.as_ref(), "tree lookup", || {
            old_tree.lookup_entry_by_path(rela_path.as_ref())
        })? {
            Some(entry) => (entry.object_id(), entry.mode().kind()),
            // Not in the tree: an addition. Lookup errors are not absence.
            None => (
                repo.object_hash().null(),
                gix::object::tree::EntryKind::Blob,
            ),
        };
        if old_kind == gix::object::tree::EntryKind::Link
            || old_kind == gix::object::tree::EntryKind::Commit
            || std::fs::symlink_metadata(workdir.join(&path))
                .ok()
                .is_some_and(|metadata| metadata.file_type().is_symlink())
        {
            bail!("gix worktree diff of a symlink or gitlink requires CLI fallback");
        }
        // `git diff HEAD` reads the worktree only through index entries: a path
        // dropped from the index (`git rm --cached`) is a deletion even while
        // its file is still on disk. Such a row is never memoized, because the
        // memo key does not record index membership.
        let tracked = index
            .entry_index_by_path(rela.as_ref() as &gix::bstr::BStr)
            .is_ok();
        let memo_key = if tracked {
            worktree_diff_memo_key(&workdir, rela.as_ref(), old_id, &mut attribute_signatures)
        } else {
            None
        };
        if let Some(key) = memo_key.as_ref() {
            let entry = memoized_worktree_entry(key);
            if key.file.modified < diff_started - WORKTREE_DIFF_RACY_MARGIN
                && let Some(entry) = entry
            {
                WORKTREE_DIFF_MEMO_HITS.fetch_add(1, Ordering::Relaxed);
                out.push(entry);
                continue;
            }
        }
        path_operation(rela.as_ref(), "load old resource", || {
            cache
                .platform_mut()
                .set_resource(
                    Some(old_id),
                    old_kind,
                    rela.as_ref(),
                    gix::diff::blob::ResourceKind::OldOrSource,
                    &repo.objects,
                )
                .map_err(|error| error.into_error())
        })?;
        // The worktree-side object ID is unknown, so read from the configured
        // worktree root. A missing file there is an absent resource.
        let routed = if tracked {
            path_operation(rela.as_ref(), "load worktree resource", || {
                route.route_worktree_side(
                    &filter_repo,
                    &workdir,
                    rela.as_ref(),
                    &path,
                    cache.platform_mut(),
                )
            })?
        } else {
            None
        };
        path_operation(rela.as_ref(), "load worktree resource", || match routed {
            None if !tracked => {
                // Absent new side: a null id with the worktree root detached.
                let platform = cache.platform_mut();
                let saved = platform.filter.roots.new_root.take();
                let set_result = platform
                    .set_resource(
                        Some(repo.object_hash().null()),
                        gix::object::tree::EntryKind::Blob,
                        rela.as_ref(),
                        gix::diff::blob::ResourceKind::NewOrDestination,
                        &repo.objects,
                    )
                    .map_err(|error| error.into_error());
                platform.filter.roots.new_root = saved;
                set_result
            }
            Some(bytes) => {
                let id =
                    gix::objs::compute_hash(repo.object_hash(), gix::objs::Kind::Blob, &bytes)?;
                let overlay = filter_route::Overlay {
                    id,
                    bytes: &bytes,
                    inner: &repo.objects,
                };
                let platform = cache.platform_mut();
                let saved = platform.filter.roots.new_root.take();
                let set_result = platform
                    .set_resource(
                        Some(id),
                        gix::object::tree::EntryKind::Blob,
                        rela.as_ref(),
                        gix::diff::blob::ResourceKind::NewOrDestination,
                        &overlay,
                    )
                    .map_err(|error| error.into_error());
                platform.filter.roots.new_root = saved;
                set_result
            }
            None => cache
                .platform_mut()
                .set_resource(
                    None,
                    gix::object::tree::EntryKind::Blob,
                    rela.as_ref(),
                    gix::diff::blob::ResourceKind::NewOrDestination,
                    &repo.objects,
                )
                .map_err(|error| error.into_error()),
        })?;
        let prep = path_operation(rela.as_ref(), "prepare diff", || {
            cache
                .platform_mut()
                .prepare_diff()
                .map_err(|error| error.into_error())
        })?;
        match prep.operation {
            gix::diff::blob::platform::prepare_diff::Operation::InternalDiff {
                algorithm,
                change,
            } => {
                let input = change.patch_input();
                let d = gix::diff::blob::Diff::compute(algorithm, &input);
                out.push(DiffEntry {
                    path,
                    added: d.count_additions(),
                    deleted: d.count_removals(),
                    binary: false,
                });
            }
            gix::diff::blob::platform::prepare_diff::Operation::SourceOrDestinationIsBinary => {
                out.push(DiffEntry {
                    path,
                    added: 0,
                    deleted: 0,
                    binary: true,
                });
            }
            gix::diff::blob::platform::prepare_diff::Operation::ExternalCommand { .. } => {
                bail!("gix external diff/filter disposition requires CLI fallback for {path:?}")
            }
            gix::diff::blob::platform::prepare_diff::Operation::NeitherExists => {
                return path_operation(
                    rela.as_ref(),
                    "prepare diff",
                    || -> Result<Vec<DiffEntry>> {
                        bail!("both worktree diff resources are absent")
                    },
                );
            }
        }
        if let Some(key) = memo_key
            && key.file.modified < diff_started - WORKTREE_DIFF_RACY_MARGIN
            && let Some(entry) = out.last()
        {
            remember_worktree_entry(key, entry.clone());
        }
        cache.platform_mut().clear_resource_cache_keep_allocation();
    }
    Ok(out)
}

fn status_with_index<'repo>(
    repo: &'repo gix::Repository,
    index: gix::worktree::IndexPersistedOrInMemory,
) -> Result<gix::status::Platform<'repo, gix::progress::Discard>> {
    Ok(super::read_budget::budgeted_status(repo)?.index(index))
}

fn hex_path(path: &[u8]) -> String {
    path.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Per-path error boundary, kept as a closure seam so each gix operation's
/// failure path can be exercised without corrupting a real object database.
fn path_operation<T, E>(
    path: &[u8],
    stage: &str,
    operation: impl FnOnce() -> std::result::Result<T, E>,
) -> Result<T>
where
    E: Into<anyhow::Error>,
{
    operation()
        .map_err(Into::into)
        .with_context(|| format!("gix {stage} failed for path bytes {}", hex_path(path)))
}

#[cfg(test)]
mod tests {
    #[derive(Clone)]
    struct Counted(Vec<u8>);
    thread_local!(static EQS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });
    // Hash agrees with the counting `PartialEq` below: both use the bytes.
    impl std::hash::Hash for Counted {
        fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
            self.0.hash(state);
        }
    }
    impl PartialEq for Counted {
        fn eq(&self, o: &Self) -> bool {
            EQS.with(|c| c.set(c.get() + 1));
            self.0 == o.0
        }
    }
    impl Eq for Counted {}

    #[test]
    fn dedup_is_linear_and_order_preserving() {
        let n = 40_000usize;
        let mut items: Vec<Counted> = Vec::new();
        for i in 0..n {
            // Raw non-UTF-8 bytes, long shared prefix.
            let mut b = vec![b'd'; 200];
            b.extend_from_slice(&(i as u32).to_be_bytes());
            b.push(0xff);
            items.push(Counted(b));
        }
        let mut input = items.clone();
        input.extend(items.iter().rev().cloned()); // every path twice
        EQS.with(|c| c.set(0));
        let out = dedup_in_order(input);
        let eqs = EQS.with(|c| c.get());
        assert_eq!(out.len(), n);
        assert!(out.iter().zip(&items).all(|(a, b)| a.0 == b.0));
        // Quadratic would be ~n^2/2 = 800M comparisons.
        assert!(eqs < 4 * n, "too many comparisons: {eqs}");
    }

    use super::*;
    use crate::git::testutil::TestRepo;

    fn backdate(path: &std::path::Path, seconds: u64) {
        let modified = SystemTime::now() - Duration::from_secs(seconds);
        std::fs::File::open(path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }

    #[test]
    fn core_attributes_file_uses_gix_path_interpolation() {
        let repo = TestRepo::new("memo-attributes-path-interpolation");
        let configured = "%(prefix)/etc/gitattributes";
        repo.out(&["config", "core.attributesFile", configured]);
        let gr = gix::discover(&repo.dir).unwrap();

        let expected = gr
            .config_snapshot()
            .trusted_path("core.attributesFile")
            .unwrap_or_default();
        assert!(expected.is_some(), "gix should resolve %(prefix) here");
        assert_eq!(expanded_attributes_file(&gr), expected);
        assert_ne!(expected, Some(std::path::PathBuf::from(configured)));
    }

    fn clean_runs(repo: &TestRepo) -> usize {
        std::fs::read_to_string(repo.dir.join("clean-ran"))
            .unwrap()
            .lines()
            .count()
    }

    #[test]
    fn stable_backdated_filtered_worktree_is_memoized_across_diffs() {
        let repo = filtered_dirty_repo("memo-filtered-worktree");
        let tracked = repo.dir.join("tracked.txt");
        backdate(&tracked, 10);

        for _ in 0..5 {
            assert!(
                diff_entries(&repo.dir, "HEAD")
                    .unwrap()
                    .iter()
                    .any(|entry| { entry.path == "tracked.txt" })
            );
        }
        assert_eq!(clean_runs(&repo), 3, "only the first diff should run clean");

        std::fs::write(&tracked, "new\ncontent\nwith\nfour\nlines\n").unwrap();
        backdate(&tracked, 11);
        let native = totals(&repo.dir, "HEAD").unwrap();
        assert_eq!(native, cli_totals_with_nonrequired_filter(&repo, "HEAD"));
        assert_eq!(
            clean_runs(&repo),
            8,
            "rewritten content should run clean once for its five lines"
        );
    }

    /// THE-3432: an mtime-preserving rewrite (`cp -p`, `rsync -a`, `tar x`)
    /// with same-size content must not serve the memoized row.
    #[test]
    fn mtime_preserving_same_size_rewrite_invalidates_the_memo() {
        let repo = filtered_dirty_repo("memo-mtime-preserving-rewrite");
        let tracked = repo.dir.join("tracked.txt");
        let identity = crate::plugin::platform::voice_model_identity_metadata(
            &std::fs::metadata(&tracked).unwrap(),
        );
        if identity.0.is_none()
            || identity.1.is_none()
            || identity.2.is_none()
            || identity.3.is_none()
        {
            return;
        }
        backdate(&tracked, 10);
        let modified = std::fs::metadata(&tracked).unwrap().modified().unwrap();
        let first = totals(&repo.dir, "HEAD").unwrap();
        assert_eq!(first, cli_totals_with_nonrequired_filter(&repo, "HEAD"));

        // Same 14-byte length, different lines, original mtime restored.
        std::fs::write(&tracked, "x\ny\nz\nw\nv\nu\nt\n").unwrap();
        std::fs::File::open(&tracked)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let after = std::fs::metadata(&tracked).unwrap();
        assert_eq!(after.len(), 14);
        assert_eq!(after.modified().unwrap(), modified);

        let native = totals(&repo.dir, "HEAD").unwrap();
        assert_ne!(native, first, "stale memoized row served");
        assert_eq!(native, cli_totals_with_nonrequired_filter(&repo, "HEAD"));
    }

    #[test]
    fn fresh_filtered_worktree_files_are_never_memoized() {
        let repo = filtered_dirty_repo("memo-fresh-filtered-worktree");
        let tracked = repo.dir.join("tracked.txt");
        for _ in 0..2 {
            let native = totals(&repo.dir, "HEAD").unwrap();
            assert_eq!(native, cli_totals_with_nonrequired_filter(&repo, "HEAD"));
        }
        assert_eq!(
            clean_runs(&repo),
            6,
            "each fresh native diff should run clean for the three-line file"
        );

        // Same byte length and a fresh timestamp: the stat signature changes,
        // while the racy window independently prevents lookup and insertion.
        std::fs::write(&tracked, "onelong\nthree\n").unwrap();
        let native = totals(&repo.dir, "HEAD").unwrap();
        assert_eq!(native, cli_totals_with_nonrequired_filter(&repo, "HEAD"));
        assert_eq!(clean_runs(&repo), 8);
    }

    /// Sibling paths share their ancestors' `.gitattributes` signatures
    /// within one diff: each directory is read once, and a later path sees
    /// the signature the first one recorded, not a second `stat`.
    #[test]
    fn nested_attribute_signatures_are_read_once_per_diff() {
        let root = tempfile::tempdir().unwrap();
        let workdir = root.path();
        std::fs::create_dir_all(workdir.join("a/b")).unwrap();
        std::fs::write(workdir.join("a/.gitattributes"), "*.txt text\n").unwrap();
        for name in ["one.txt", "two.txt"] {
            std::fs::write(workdir.join("a/b").join(name), "content\n").unwrap();
        }
        let old_id = gix::hash::Kind::Sha1.null();

        let mut signatures = AttributeSignatures::default();
        let first =
            worktree_diff_memo_key(workdir, b"a/b/one.txt", old_id, &mut signatures).unwrap();
        assert_eq!(first.attributes.len(), 2);
        assert!(first.attributes[0].is_none(), "a/b has no .gitattributes");
        assert!(first.attributes[1].is_some(), "a/.gitattributes is signed");
        assert_eq!(signatures.by_directory.len(), 2);

        // Rewriting the file between the two paths is how a second `stat`
        // would show: the length is part of the signature.
        std::fs::write(workdir.join("a/.gitattributes"), "*.txt text eol=lf\n").unwrap();
        let second =
            worktree_diff_memo_key(workdir, b"a/b/two.txt", old_id, &mut signatures).unwrap();
        assert_eq!(second.attributes, first.attributes);
        assert_eq!(signatures.by_directory.len(), 2);

        // The next diff starts from an empty set and sees the edit.
        let next = worktree_diff_memo_key(
            workdir,
            b"a/b/two.txt",
            old_id,
            &mut AttributeSignatures::default(),
        )
        .unwrap();
        assert_ne!(next.attributes, first.attributes);

        // A path with no worktree file is not memoized and signs nothing.
        let mut unused = AttributeSignatures::default();
        assert!(worktree_diff_memo_key(workdir, b"a/b/gone.txt", old_id, &mut unused).is_none());
        assert!(unused.by_directory.is_empty());
    }

    #[test]
    fn info_attributes_change_invalidates_a_backdated_entry() {
        let repo = filtered_dirty_repo("memo-info-attributes");
        backdate(&repo.dir.join("tracked.txt"), 10);
        for _ in 0..2 {
            assert!(
                diff_entries(&repo.dir, "HEAD")
                    .unwrap()
                    .iter()
                    .any(|entry| { entry.path == "tracked.txt" && !entry.binary })
            );
        }

        let info = repo.dir.join(".git/info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(info.join("attributes"), "tracked.txt -diff\n").unwrap();
        let changed = diff_entries(&repo.dir, "HEAD").unwrap();
        assert!(
            changed
                .iter()
                .any(|entry| { entry.path == "tracked.txt" && entry.binary }),
            "info/attributes edit must invalidate the cached text row: {changed:?}"
        );
    }

    #[test]
    fn nested_attributes_change_invalidates_a_backdated_entry() {
        let repo = TestRepo::new("memo-nested-attributes");
        commit_nested(&repo, "sub/tracked.txt", "one\ntwo\n", "seed");
        repo.out(&["config", "filter.tgtest.clean", "cat"]);
        repo.out(&["config", "filter.tgtest.smudge", "cat"]);
        repo.out(&["config", "filter.tgtest.required", "true"]);
        std::fs::write(repo.dir.join(".gitattributes"), "*.txt filter=tgtest\n").unwrap();
        std::fs::write(repo.dir.join("sub/tracked.txt"), "one\ntwo\nthree\n").unwrap();
        backdate(&repo.dir.join("sub/tracked.txt"), 10);
        for _ in 0..2 {
            assert!(
                diff_entries(&repo.dir, "HEAD")
                    .unwrap()
                    .iter()
                    .any(|entry| { entry.path == "sub/tracked.txt" && !entry.binary })
            );
        }

        std::fs::write(repo.dir.join("sub/.gitattributes"), "tracked.txt -diff\n").unwrap();
        let changed = diff_entries(&repo.dir, "HEAD").unwrap();
        assert!(
            changed
                .iter()
                .any(|entry| { entry.path == "sub/tracked.txt" && entry.binary }),
            "nested .gitattributes edit must invalidate the cached text row: {changed:?}"
        );
    }

    #[test]
    fn linked_worktree_common_config_change_invalidates_the_memo() {
        let repo = TestRepo::new("memo-linked-config");
        repo.commit_file(
            ".gitattributes",
            "tracked.txt filter=tgtest\n",
            "attributes",
        );
        repo.commit_file("tracked.txt", "one\ntwo\n", "seed");
        let first_marker = repo.dir.join("clean-first");
        let second_marker = repo.dir.join("clean-second");
        repo.out(&[
            "config",
            "filter.tgtest.clean",
            &format!("tee -a {}", first_marker.display()),
        ]);
        repo.out(&["config", "filter.tgtest.smudge", "cat"]);
        repo.out(&["config", "filter.tgtest.required", "true"]);
        let linked_parent = tempfile::tempdir().unwrap();
        let linked = linked_parent.path().join("wt");
        repo.out(&["worktree", "add", linked.to_str().unwrap(), "-b", "linked"]);
        std::fs::write(linked.join("tracked.txt"), "one\ntwo\nthree\n").unwrap();
        backdate(&linked.join("tracked.txt"), 10);
        for _ in 0..2 {
            assert!(
                diff_entries(&linked, "HEAD")
                    .unwrap()
                    .iter()
                    .any(|entry| { entry.path == "tracked.txt" })
            );
        }
        assert!(first_marker.is_file(), "initial clean filter should run");

        repo.out(&[
            "config",
            "filter.tgtest.clean",
            &format!("tee -a {}", second_marker.display()),
        ]);
        assert!(
            diff_entries(&linked, "HEAD")
                .unwrap()
                .iter()
                .any(|entry| { entry.path == "tracked.txt" })
        );
        assert!(
            std::fs::metadata(&second_marker).is_ok_and(|metadata| metadata.len() > 0),
            "common config edit must invalidate linked-worktree memo and run the new filter"
        );
    }

    /// Our own child processes as `(state, comm)` — naming them, because
    /// "5 children leaked" does not say which spawn site to fix.
    ///
    /// A runtime probe rather than a compile-time platform gate: this crate's
    /// platform ratchet keeps per-OS compilation out of service logic, and where
    /// `/proc` is absent there is simply nothing to count.
    fn own_children() -> Vec<(String, String)> {
        let me = std::process::id();
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for e in entries.filter_map(Result::ok) {
            let Ok(stat) = std::fs::read_to_string(e.path().join("stat")) else {
                continue;
            };
            // comm can contain spaces and parens, so split on the LAST ')'.
            let Some((head, rest)) = stat.rsplit_once(") ") else {
                continue;
            };
            let comm = head.split_once(" (").map(|(_, c)| c).unwrap_or("?");
            let mut f = rest.split_whitespace();
            let state = f.next().unwrap_or("?");
            if f.next().and_then(|p| p.parse::<u32>().ok()) == Some(me) {
                out.push((state.to_string(), comm.to_string()));
            }
        }
        out
    }

    /// A repo whose `tracked.txt` goes through a long-running `process` filter
    /// (`cat`, the stand-in for `git-lfs filter-process`) and whose worktree is
    /// dirty, so any content comparison must actually run that filter.
    fn filtered_dirty_repo(name: &str) -> TestRepo {
        let repo = TestRepo::new(name);
        repo.commit_file("tracked.txt", "one\ntwo\n", "seed");
        // git-lfs's own shape: all three programs, and `required`. `cat` is a
        // faithful stand-in — as a one-shot it is an identity clean filter, and
        // as a `process` it fails the long-running handshake, which is the
        // gix-filter path that drops the child without waiting.
        let ran = repo.dir.join("clean-ran");
        repo.out(&[
            "config",
            "filter.tgtest.clean",
            &format!("tee -a {}", ran.display()),
        ]);
        repo.out(&["config", "filter.tgtest.smudge", "cat"]);
        repo.out(&["config", "filter.tgtest.process", "cat"]);
        repo.out(&["config", "filter.tgtest.required", "true"]);
        std::fs::write(
            repo.dir.join(".gitattributes"),
            "tracked.txt filter=tgtest\n",
        )
        .unwrap();
        std::fs::write(repo.dir.join("tracked.txt"), "one\ntwo\nthree\n").unwrap();
        repo
    }

    /// Which of the two calls in `tree_to_worktree` spawns the filter: the diff
    /// resource cache we reap, or the `gix` status walk that finds the paths.
    /// Run alone, the status walk should leave nothing behind.
    #[test]
    fn a_status_walk_leaves_no_unreaped_filter_process() {
        // No procfs, no observation — see `own_children`.
        if !cfg!(target_os = "linux") {
            return;
        }

        let repo = filtered_dirty_repo("reap-filters-status");
        let before = own_children().len();
        for _ in 0..5 {
            let gr = gix::discover(&repo.dir).unwrap();
            let iter = gr
                .status(gix::progress::Discard)
                .unwrap()
                .untracked_files(gix::status::UntrackedFiles::None)
                .into_iter(None)
                .unwrap();
            for item in iter {
                // `unwrap()` already panics on an error, so nothing is being
                // swallowed here — a bare statement drops the item just the same.
                item.unwrap();
            }
        }
        let after = own_children();
        assert!(
            after.len() <= before,
            "a gix status walk left {} unreaped child process(es) behind \
             (before={before}, after={}): {after:?}",
            after.len().saturating_sub(before),
            after.len()
        );
    }

    /// A worktree diff against a repo configured with a long-running
    /// `filter.*.process` driver must leave **no** unreaped child behind.
    ///
    /// This is the 4,408-zombie regression. Counting real children rather than
    /// mocking: the defect was that `std::process::Child` is not waited on at
    /// drop, and only the process table can show that.
    #[test]
    fn a_worktree_diff_leaves_no_unreaped_filter_process() {
        // No procfs, no observation — see `own_children`.
        if !cfg!(target_os = "linux") {
            return;
        }

        let repo = filtered_dirty_repo("reap-filters");
        let before = own_children().len();
        // Several diffs: one leak per call is what produced thousands.
        for _ in 0..5 {
            let entries = diff_entries(&repo.dir, "HEAD").expect("worktree diff");
            // Guard against passing for the wrong reason: a diff that silently
            // stopped filtering would also leave no children behind.
            assert!(
                entries.iter().any(|e| e.path == "tracked.txt"),
                "the filtered path dropped out of the diff: {entries:?}"
            );
        }
        assert!(
            repo.dir.join("clean-ran").exists(),
            "the clean filter never ran, so this proves nothing about reaping it"
        );
        let after = own_children();
        assert!(
            after.len() <= before,
            "a worktree diff left {} unreaped child process(es) behind \
             (before={before}, after={}): {after:?}",
            after.len().saturating_sub(before),
            after.len()
        );
    }

    /// `commit_file` writes with `fs::write`, which does not create parents;
    /// these cases deliberately use nested paths, so make the directory first.
    fn commit_nested(repo: &TestRepo, path: &str, content: &str, msg: &str) {
        if let Some(parent) = std::path::Path::new(path).parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(repo.dir.join(parent)).unwrap();
        }
        repo.commit_file(path, content, msg);
    }

    /// `git diff --numstat <spec>` reduced to `(added, deleted)` — the exact
    /// output the native path must reproduce.
    fn cli_totals(
        repo: &TestRepo,
        spec: &str,
    ) -> (super::super::DiffCount, super::super::DiffCount) {
        let out = repo.out_bytes(&[
            "-c",
            "core.quotePath=false",
            "diff",
            "--numstat",
            "-z",
            "--no-renames",
            spec,
        ]);
        super::super::typed_numstat_z(&out).expect("numstat parses")
    }

    /// Git's process filter in `filtered_dirty_repo` intentionally is not a
    /// protocol implementation. Make its required failure nonfatal so Git
    /// leaves the identity-filtered content unchanged for a totals comparison.
    fn cli_totals_with_nonrequired_filter(
        repo: &TestRepo,
        spec: &str,
    ) -> (super::super::DiffCount, super::super::DiffCount) {
        let out = repo.out_bytes(&[
            "-c",
            "filter.tgtest.required=false",
            "-c",
            "core.quotePath=false",
            "diff",
            "--numstat",
            "-z",
            "--no-renames",
            spec,
        ]);
        super::super::typed_numstat_z(&out).expect("numstat parses")
    }

    /// Every native read must agree with the CLI it replaced. A performance
    /// change that silently reports different line counts is worse than the
    /// cost it removed, so parity is asserted against real `git`, not against
    /// hand-written expectations.
    fn assert_parity(repo: &TestRepo, spec: &str) {
        let want = cli_totals(repo, spec);
        let got = totals(&repo.dir, spec).unwrap_or_else(|e| panic!("native {spec}: {e}"));
        assert_eq!(got, want, "numstat totals diverged for spec {spec:?}");
    }

    fn assert_backend_rows_match_cli(repo: &TestRepo, spec: &str) {
        use super::super::{CliGit, GitBackend as _, GitLoc, GixGit};

        let loc = GitLoc::Local(repo.dir.clone());
        let rows = |mut entries: Vec<DiffEntry>| {
            entries.sort_by(|left, right| left.path.cmp(&right.path));
            entries
                .into_iter()
                .map(|entry| (entry.path, entry.added, entry.deleted, entry.binary))
                .collect::<Vec<_>>()
        };
        let expected = CliGit.diff_files(&loc, spec).expect("CLI diff rows");
        let actual = GixGit::new()
            .diff_files(&loc, spec)
            .unwrap_or_else(|error| panic!("gix diff {spec}: {error}"));
        assert_eq!(
            rows(actual),
            rows(expected),
            "GixGit rows diverged from CliGit for {spec:?}"
        );
    }

    #[test]
    fn staged_and_unstaged_edits_to_one_path_match_cli_rows() {
        let repo = TestRepo::new("nd-staged-plus-unstaged");
        repo.commit_file("same.txt", "one\ntwo\n", "seed");
        std::fs::write(repo.dir.join("same.txt"), "one\nstaged\n").unwrap();
        repo.out(&["add", "same.txt"]);
        std::fs::write(repo.dir.join("same.txt"), "one\nstaged\nunstaged\n").unwrap();

        assert_backend_rows_match_cli(&repo, "HEAD");
    }

    #[test]
    fn intent_to_add_matches_cli_rows() {
        let repo = TestRepo::new("nd-intent-to-add");
        repo.commit_file("base.txt", "base\n", "seed");
        std::fs::write(repo.dir.join("intent.txt"), "new\nfile\n").unwrap();
        repo.out(&["add", "-N", "intent.txt"]);

        assert_backend_rows_match_cli(&repo, "HEAD");
    }

    #[test]
    fn symmetric_range_matches_the_cli() {
        let repo = TestRepo::new("nd-sym");
        repo.commit_file("a.txt", "one\ntwo\n", "base");
        repo.out(&["checkout", "-q", "-b", "feat"]);
        repo.commit_file("a.txt", "one\ntwo\nthree\n", "add line");
        repo.commit_file("b.txt", "new\nfile\n", "add file");
        // The three-dot form is the expensive read the audit found at ~88% of a
        // core per spawn, and the one whose merge-base semantics are easiest to
        // get wrong.
        assert_parity(&repo, "main...HEAD");
        assert_parity(&repo, "main..HEAD");
    }

    #[test]
    fn worktree_diff_matches_the_cli_including_staged_and_untracked() {
        let repo = TestRepo::new("nd-wt");
        repo.commit_file("a.txt", "one\ntwo\n", "base");
        // Unstaged edit.
        std::fs::write(repo.dir.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        assert_parity(&repo, "HEAD");
        // Staged edit — `git diff HEAD` counts it, so the native path must too.
        std::fs::write(repo.dir.join("c.txt"), "c\n").unwrap();
        repo.out(&["add", "c.txt"]);
        assert_parity(&repo, "HEAD");
        // An UNTRACKED file must NOT be counted: `git diff HEAD` ignores it,
        // but gix's status finds it via the dirwalk, so the dirwalk has to be
        // off or every count inflates.
        std::fs::write(repo.dir.join("untracked.txt"), "u\nu\nu\n").unwrap();
        assert_parity(&repo, "HEAD");
    }

    #[test]
    fn staged_addition_removed_from_disk_falls_back_to_cli_rows() {
        let repo = TestRepo::new("nd-staged-addition-removed-from-disk");
        repo.commit_file("base.txt", "base\n", "seed");
        let path = repo.dir.join("removed.txt");
        std::fs::write(&path, "staged addition\n").unwrap();
        repo.out(&["add", "removed.txt"]);
        std::fs::remove_file(path).unwrap();

        let error =
            diff_entries(&repo.dir, "HEAD").expect_err("native diff must reject absent sides");
        assert!(
            error
                .to_string()
                .contains("prepare diff failed for path bytes")
        );
        assert_backend_rows_match_cli(&repo, "HEAD");
    }

    #[test]
    fn worktree_binary_and_deleted_file_match_the_cli() {
        let repo = TestRepo::new("nd-wt-binary-delete");
        repo.commit_file("deleted.txt", "one\ntwo\n", "base");
        std::fs::write(repo.dir.join("blob.bin"), [0u8, 1, 0, 2]).unwrap();
        repo.out(&["add", "blob.bin"]);
        repo.out(&["commit", "-q", "-m", "add binary"]);
        std::fs::remove_file(repo.dir.join("deleted.txt")).unwrap();
        std::fs::write(repo.dir.join("blob.bin"), [0u8, 3, 0, 4]).unwrap();
        assert_parity(&repo, "HEAD");
        let entries = diff_entries(&repo.dir, "HEAD").unwrap();
        assert!(entries.iter().any(|entry| entry.path == "deleted.txt"));
        assert!(entries.iter().any(|entry| entry.path == "blob.bin"));
    }

    #[test]
    fn worktree_symlink_retarget_matches_cli_rows() {
        use std::process::Command;

        let repo = TestRepo::new("nd-symlink-retarget");
        let link = repo.dir.join("link");
        let created = Command::new("ln")
            .args(["-s", "old-target"])
            .arg(&link)
            .output();
        let Ok(created) = created else {
            return;
        };
        if !created.status.success() {
            return;
        }
        repo.out(&["add", "link"]);
        repo.out(&["commit", "-q", "-m", "seed"]);
        let retargeted = Command::new("ln")
            .args(["-sfn", "new-target"])
            .arg(&link)
            .output();
        let Ok(retargeted) = retargeted else {
            return;
        };
        if !retargeted.status.success() {
            return;
        }

        assert!(diff_entries(&repo.dir, "HEAD").is_err());
        assert_backend_rows_match_cli(&repo, "HEAD");
    }

    #[test]
    fn moved_nested_gitlink_matches_cli_for_worktree_and_tree_range() {
        let repo = TestRepo::new("nd-moved-gitlink");
        repo.commit_file("base.txt", "base\n", "base");
        std::fs::create_dir_all(repo.dir.join("sub")).unwrap();
        repo.out(&["-C", "sub", "init", "-q"]);
        repo.out(&["-C", "sub", "config", "user.name", "Test"]);
        repo.out(&["-C", "sub", "config", "user.email", "test@example.invalid"]);
        std::fs::write(repo.dir.join("sub/nested.txt"), "first\n").unwrap();
        repo.out(&["-C", "sub", "add", "nested.txt"]);
        repo.out(&[
            "-C",
            "sub",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "first",
        ]);
        repo.out(&["-c", "advice.addEmbeddedRepo=false", "add", "sub"]);
        repo.out(&["commit", "-q", "-m", "add gitlink"]);

        std::fs::write(repo.dir.join("sub/nested.txt"), "first\nsecond\n").unwrap();
        repo.out(&["-C", "sub", "add", "nested.txt"]);
        repo.out(&[
            "-C",
            "sub",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "move nested HEAD",
        ]);
        assert!(diff_entries(&repo.dir, "HEAD").is_err());
        assert_backend_rows_match_cli(&repo, "HEAD");

        repo.out(&["add", "sub"]);
        repo.out(&["commit", "-q", "-m", "advance gitlink"]);

        let mut tree_rows = diff_entries(&repo.dir, "HEAD~1..HEAD").unwrap();
        tree_rows.sort_by(|left, right| left.path.cmp(&right.path));
        assert_eq!(
            tree_rows
                .into_iter()
                .map(|entry| (entry.path, entry.added, entry.deleted, entry.binary))
                .collect::<Vec<_>>(),
            vec![("sub".to_owned(), 1, 1, false)]
        );
        assert_backend_rows_match_cli(&repo, "HEAD~1..HEAD");
    }

    fn sorted_rows(entries: Vec<DiffEntry>) -> Vec<(String, u32, u32, bool)> {
        let mut rows: Vec<_> = entries
            .into_iter()
            .map(|entry| (entry.path, entry.added, entry.deleted, entry.binary))
            .collect();
        rows.sort();
        rows
    }

    /// Git renders one gitlink side as one `Subproject commit` line, so an
    /// added gitlink is `1 0` and a removed one `0 1` — not `1 1`.
    #[test]
    fn added_and_removed_gitlinks_match_cli_rows() {
        let repo = TestRepo::new("nd-gitlink-add-remove");
        repo.commit_file("base.txt", "base\n", "base");
        let target = repo.out(&["rev-parse", "HEAD"]);
        repo.out(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},sub", target.trim()),
        ]);
        repo.out(&["commit", "-q", "-m", "add gitlink"]);
        assert_eq!(
            sorted_rows(diff_entries(&repo.dir, "HEAD~1..HEAD").unwrap()),
            vec![("sub".to_owned(), 1, 0, false)]
        );
        assert_backend_rows_match_cli(&repo, "HEAD~1..HEAD");

        repo.out(&["update-index", "--force-remove", "sub"]);
        repo.out(&["commit", "-q", "-m", "remove gitlink"]);
        assert_eq!(
            sorted_rows(diff_entries(&repo.dir, "HEAD~1..HEAD").unwrap()),
            vec![("sub".to_owned(), 0, 1, false)]
        );
        assert_backend_rows_match_cli(&repo, "HEAD~1..HEAD");
    }

    /// A blob <-> gitlink type change diffs the blob's lines against the
    /// gitlink's one line; the native path must not guess `1 1`.
    #[test]
    fn blob_gitlink_type_change_falls_back_to_cli_rows() {
        let repo = TestRepo::new("nd-blob-gitlink-typechange");
        repo.commit_file("sub", "one\ntwo\n", "blob");
        let target = repo.out(&["rev-parse", "HEAD"]);
        repo.out(&[
            "update-index",
            "--cacheinfo",
            &format!("160000,{},sub", target.trim()),
        ]);
        repo.out(&["commit", "-q", "-m", "blob to gitlink"]);
        for spec in ["HEAD~1..HEAD", "HEAD..HEAD~1"] {
            assert!(diff_entries(&repo.dir, spec).is_err(), "{spec}");
            assert_backend_rows_match_cli(&repo, spec);
        }
    }

    #[test]
    fn worktree_status_and_membership_share_the_captured_index() {
        let repo = TestRepo::new("nd-status-index-snapshot");
        repo.commit_file("same.txt", "one\ntwo\n", "same");
        let gr = gix::discover(&repo.dir).unwrap();
        let index = gr.index_or_empty().unwrap();
        assert!(
            index
                .entry_index_by_path(gix::bstr::BStr::new(b"same.txt"))
                .is_ok()
        );

        // Replace the on-disk index after capture, as `git rm --cached` does.
        // Status and the later membership check must still see the same snapshot.
        repo.out(&["rm", "-q", "--cached", "same.txt"]);

        let mut captured_status = status_with_index(
            &gr,
            gix::worktree::IndexPersistedOrInMemory::Persisted(index.clone()),
        )
        .unwrap()
        .tree_index_track_renames(gix::status::tree_index::TrackRenames::Disabled)
        .untracked_files(gix::status::UntrackedFiles::None)
        .into_iter(None)
        .unwrap();
        assert!(captured_status.next().is_none());
        assert!(
            index
                .entry_index_by_path(gix::bstr::BStr::new(b"same.txt"))
                .is_ok()
        );

        let mut current_status = super::super::read_budget::budgeted_status(&gr)
            .unwrap()
            .tree_index_track_renames(gix::status::tree_index::TrackRenames::Disabled)
            .untracked_files(gix::status::UntrackedFiles::None)
            .into_iter(None)
            .unwrap();
        assert!(current_status.next().unwrap().is_ok());
    }

    /// `git rm --cached` leaves the file on disk but out of the index, and
    /// `git diff HEAD` reports it deleted: the worktree is read only through
    /// index entries.
    #[test]
    fn path_removed_from_index_but_kept_on_disk_is_a_deletion() {
        let repo = TestRepo::new("nd-rm-cached");
        repo.commit_file("same.txt", "one\ntwo\n", "same");
        repo.commit_file("edited.txt", "one\ntwo\n", "edited");
        std::fs::write(repo.dir.join("edited.txt"), "three\n").unwrap();
        backdate(&repo.dir.join("edited.txt"), 10);
        // Warm the memo with a real emitted edit. The unchanged retained file
        // covers the clean deletion case, while edited.txt proves membership
        // removal bypasses a cached worktree row.
        assert_eq!(
            sorted_rows(diff_entries(&repo.dir, "HEAD").unwrap()),
            vec![("edited.txt".to_owned(), 1, 2, false)]
        );
        repo.out(&["rm", "-q", "--cached", "same.txt", "edited.txt"]);

        assert_eq!(
            sorted_rows(diff_entries(&repo.dir, "HEAD").unwrap()),
            vec![
                ("edited.txt".to_owned(), 0, 2, false),
                ("same.txt".to_owned(), 0, 2, false),
            ]
        );
        assert_backend_rows_match_cli(&repo, "HEAD");
    }

    #[test]
    fn per_file_entries_match_the_cli_rows() {
        let repo = TestRepo::new("nd-rows");
        repo.commit_file("a.txt", "one\n", "base");
        repo.commit_file("kind.txt", "link-target\n", "base type");
        repo.out(&["checkout", "-q", "-b", "feat"]);
        repo.commit_file("a.txt", "one\ntwo\n", "edit a");
        let link_blob = repo.out(&["hash-object", "kind.txt"]);
        repo.out(&[
            "update-index",
            "--cacheinfo",
            "120000",
            link_blob.trim(),
            "kind.txt",
        ]);
        repo.out(&["commit", "-q", "-m", "change file to symlink"]);
        commit_nested(&repo, "dir/b.txt", "b\n", "add b");
        let mut got = diff_entries(&repo.dir, "main...HEAD").unwrap();
        got.sort_by(|x, y| x.path.cmp(&y.path));
        let cli = repo.out(&[
            "-c",
            "core.quotePath=false",
            "diff",
            "--numstat",
            "main...HEAD",
        ]);
        let mut want: Vec<(String, u32, u32)> = cli
            .lines()
            .filter_map(|l| {
                let mut it = l.splitn(3, '\t');
                Some((
                    it.next()?.parse().ok()?,
                    it.next()?.parse().ok()?,
                    it.next()?.to_string(),
                ))
            })
            .map(|(a, d, p): (u32, u32, String)| (p, a, d))
            .collect();
        want.sort();
        let got: Vec<(String, u32, u32)> = got
            .into_iter()
            .map(|e| (e.path, e.added, e.deleted))
            .collect();
        assert_eq!(
            got, want,
            "per-file rows diverged from `git diff --numstat`"
        );
    }

    #[test]
    fn commit_message_regex_selector_matches_cli_rows() {
        let repo = TestRepo::new("nd-commit-message-regex");
        repo.commit_file("older.txt", "older\n", "fix[0-9] literal text");
        repo.commit_file("newer.txt", "newer\n", "fix7 regex match");

        let spec = "HEAD^{/fix[0-9]}..HEAD";
        assert_backend_rows_match_cli(&repo, spec);
        assert!(
            diff_entries(&repo.dir, spec).unwrap().is_empty(),
            "the selector must resolve the newer matching commit"
        );
    }

    #[test]
    fn missing_changed_blob_aborts_native_and_uses_the_cli_result() {
        use super::super::GitBackend as _;

        let repo = TestRepo::new("nd-missing-object");
        repo.commit_file("base.txt", "base\n", "base");
        repo.out(&["checkout", "-q", "-b", "feat"]);
        repo.commit_file("changed.txt", "changed\n", "add changed file");
        let blob = repo.out(&["rev-parse", "HEAD:changed.txt"]);
        let objects = repo.out(&["rev-parse", "--git-path", "objects"]);
        let blob = blob.trim();
        let loose_object = repo
            .dir
            .join(objects.trim())
            .join(&blob[..2])
            .join(&blob[2..]);
        assert!(
            loose_object.is_file(),
            "fixture blob must be a loose object"
        );
        std::fs::remove_file(loose_object).unwrap();

        assert!(diff_entries(&repo.dir, "main...HEAD").is_err());
        let loc = super::super::GitLoc::Local(repo.dir.clone());
        let expected = super::super::CliGit
            .diff_files(&loc, "main...HEAD")
            .unwrap_err()
            .to_string();
        let actual = super::super::GixGit::new()
            .diff_files(&loc, "main...HEAD")
            .unwrap_err()
            .to_string();
        assert_eq!(
            actual, expected,
            "native failure must return the CLI fallback result"
        );
    }

    #[test]
    fn non_ascii_paths_need_no_quote_path_workaround() {
        // The CLI path passes `-c core.quotePath=false` because octal-quoted
        // paths broke the panel's exact-string join against `status -z`. gix
        // returns raw bytes, so the native path must produce the unquoted form
        // directly.
        let repo = TestRepo::new("nd-utf8");
        repo.commit_file("a.txt", "x\n", "base");
        repo.out(&["checkout", "-q", "-b", "feat"]);
        commit_nested(&repo, "docs/café.md", "hello\n", "add cafe");
        let got = diff_entries(&repo.dir, "main...HEAD").unwrap();
        assert!(
            got.iter().any(|e| e.path == "docs/café.md"),
            "expected the raw (unquoted) path, got {:?}",
            got.iter().map(|e| &e.path).collect::<Vec<_>>()
        );
    }

    #[test]
    fn binary_files_contribute_no_lines_like_numstat() {
        let repo = TestRepo::new("nd-bin");
        repo.commit_file("a.txt", "x\n", "base");
        repo.out(&["checkout", "-q", "-b", "feat"]);
        // NUL bytes make git call it binary; `--numstat` prints `-`/`-` and
        // the shared parser keeps that path with a binary marker.
        std::fs::write(repo.dir.join("blob.bin"), [0u8, 1, 2, 0, 3]).unwrap();
        repo.out(&["add", "blob.bin"]);
        repo.out(&["commit", "-q", "-m", "add binary"]);
        assert_parity(&repo, "main...HEAD");
    }

    #[test]
    fn typed_rows_match_strict_cli_parser_including_binary() {
        let repo = TestRepo::new("nd-typed");
        repo.commit_file("a.txt", "x\n", "base");
        repo.out(&["checkout", "-q", "-b", "feat"]);
        repo.commit_file("a.txt", "x\ny\n", "edit");
        std::fs::write(repo.dir.join("blob.bin"), [0u8, 1, 0, 2]).unwrap();
        repo.out(&["add", "blob.bin"]);
        repo.out(&["commit", "-q", "-m", "bin"]);
        let cli = repo.out_bytes(&[
            "-c",
            "core.quotePath=false",
            "diff",
            "--numstat",
            "-z",
            "--no-renames",
            "main...HEAD",
        ]);
        let want = super::super::parse_numstat_z(&cli).unwrap();
        let mut got = diff_entries(&repo.dir, "main...HEAD").unwrap();
        got.sort_by(|x, y| x.path.cmp(&y.path));
        let mut want = want;
        want.sort_by(|x, y| x.path.cmp(&y.path));
        assert_eq!(want.len(), got.len());
        for (w, g) in want.iter().zip(&got) {
            assert_eq!(w.path, g.path);
            assert_eq!(
                (w.added, w.deleted, w.binary),
                (g.added, g.deleted, g.binary)
            );
        }
    }

    #[test]
    fn revspec_shapes_are_distinguished() {
        // Three dots first: `"a...b".split_once("..")` would yield `("a", ".b")`
        // and silently diff against a nonexistent rev.
        assert_eq!(
            parse_spec("main...HEAD"),
            Spec::Symmetric {
                base: "main",
                head: "HEAD"
            }
        );
        assert_eq!(
            parse_spec("abc..def"),
            Spec::Range {
                from: "abc",
                to: "def"
            }
        );
        assert_eq!(parse_spec("HEAD"), Spec::Worktree { rev: "HEAD" });
        // An empty side means HEAD, as it does for git.
        assert_eq!(
            parse_spec("..b"),
            Spec::Range {
                from: "HEAD",
                to: "b"
            }
        );
        assert_eq!(
            parse_spec("a..."),
            Spec::Symmetric {
                base: "a",
                head: "HEAD"
            }
        );
    }

    #[test]
    fn path_operation_faults_abort_with_stage_and_lossless_path_bytes() {
        let path = b"dir/name\xff";
        for stage in [
            "tree lookup",
            "diff",
            "line counts",
            "load old resource",
            "load worktree resource",
            "prepare diff",
        ] {
            let error =
                path_operation::<(), anyhow::Error>(path, stage, || anyhow::bail!("injected"))
                    .expect_err("an operation fault must escape to trigger CLI fallback");
            let message = format!("{error:#}");
            assert!(message.contains(stage), "{message}");
            assert!(message.contains("6469722f6e616d65ff"), "{message}");
        }
    }

    #[test]
    fn invalid_utf8_path_is_never_converted_to_a_replacement_alias() {
        let bytes = b"file\xff";
        let typed = unsupported_path(bytes);
        assert!(is_unsupported_path(&typed));
        assert!(format!("{typed:#}").contains("66696c65ff"));
        let message = typed.to_string();
        assert!(message.contains("66696c65ff"));
        assert!(!message.contains('\u{fffd}'));
    }

    #[test]
    fn binary_only_totals_are_typed_and_match_git() {
        let repo = TestRepo::new("nd-binary-only-totals");
        repo.commit_file("base.txt", "x\n", "base");
        repo.out(&["checkout", "-q", "-b", "feat"]);
        std::fs::write(repo.dir.join("blob.bin"), [0u8, 1, 0, 2]).unwrap();
        repo.out(&["add", "blob.bin"]);
        repo.out(&["commit", "-q", "-m", "binary"]);

        let want = cli_totals(&repo, "main...HEAD");
        let got = totals(&repo.dir, "main...HEAD").unwrap();
        assert_eq!(got, want, "native totals must match real git");
        assert_eq!(
            got,
            (
                super::super::DiffCount::Binary,
                super::super::DiffCount::Binary
            )
        );
    }

    /// A filtered repository whose tracked files are rewritten with the same
    /// byte length, forcing gix's status walk to clean the worktree contents.
    fn filtered_same_size_repo(name: &str, paths: &[&str]) -> TestRepo {
        let repo = TestRepo::new(name);
        repo.commit_file(".gitattributes", "*.txt filter=tgtest\n", "attributes");
        for path in paths {
            repo.commit_file(path, "one\ntwo\n", "seed");
        }

        let marker = repo.dir.join(".git").join("clean-ran");
        repo.out(&[
            "config",
            "filter.tgtest.clean",
            &format!("tee -a {}", marker.display()),
        ]);
        repo.out(&["config", "filter.tgtest.smudge", "cat"]);
        repo.out(&["config", "filter.tgtest.process", "cat"]);
        repo.out(&["config", "filter.tgtest.required", "true"]);
        for path in paths {
            std::fs::write(repo.dir.join(path), "one\ntwx\n").unwrap();
        }
        // Start the assertion marker after setup so it proves the status walk
        // ran the filter. Keeping it in .git prevents status from reporting it.
        std::fs::write(marker, "").unwrap();
        repo
    }

    fn wait_for_children_at_most(count: usize) -> Vec<(String, String)> {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let children = own_children();
            if children.len() <= count || std::time::Instant::now() >= deadline {
                return children;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_same_size_status_walk_leaves_no_unreaped_filter_process() {
        if !cfg!(target_os = "linux") {
            return;
        }

        let repo = filtered_same_size_repo("reap-same-size-status", &["tracked.txt"]);
        let before = own_children().len();
        let mut found = false;
        for _ in 0..5 {
            let gr = discover_for_status(&repo.dir).unwrap();
            let iter = gr
                .status(gix::progress::Discard)
                .unwrap()
                .untracked_files(gix::status::UntrackedFiles::None)
                .into_iter(None)
                .unwrap();
            for item in iter {
                let item = item.unwrap();
                found |= item.location().to_vec() == b"tracked.txt";
            }
        }
        assert!(found, "status must report the same-size filtered edit");
        assert!(
            std::fs::metadata(repo.dir.join(".git").join("clean-ran"))
                .is_ok_and(|metadata| metadata.len() > 0),
            "the clean filter must run during the status walk"
        );
        let after = wait_for_children_at_most(before);
        assert!(
            after.len() <= before,
            "status walks left unreaped child process(es) behind (before={before}, after={after:?})"
        );
    }

    #[test]
    fn gix_is_dirty_on_same_size_filtered_edits_reaps_and_reports_dirty() {
        if !cfg!(target_os = "linux") {
            return;
        }

        let repo = filtered_same_size_repo(
            "reap-same-size-is-dirty",
            &["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"],
        );
        let before = own_children().len();
        for _ in 0..5 {
            assert!(
                crate::git::GitBackend::is_dirty(&crate::git::GixGit::new(), &repo.loc()).unwrap(),
                "the first same-size filtered edit must make the worktree dirty"
            );
        }
        assert!(
            std::fs::metadata(repo.dir.join(".git").join("clean-ran"))
                .is_ok_and(|metadata| metadata.len() > 0),
            "the clean filter must run in GixGit::is_dirty"
        );
        let after = wait_for_children_at_most(before);
        assert!(
            after.len() <= before,
            "is_dirty left unreaped child process(es) behind (before={before}, after={after:?})"
        );
    }

    #[test]
    fn reroute_keeps_non_required_and_clean_less_process_drivers() {
        let repo = TestRepo::new("reroute-filter-sections");
        repo.out(&["config", "filter.a.clean", "cat"]);
        repo.out(&["config", "filter.a.process", "cat"]);
        repo.out(&["config", "filter.a.required", "true"]);
        repo.out(&["config", "filter.b.clean", "cat"]);
        repo.out(&["config", "filter.b.process", "cat"]);
        repo.out(&["config", "filter.c.process", "cat"]);
        repo.out(&["config", "filter.c.required", "true"]);

        let gr = discover_for_status(&repo.dir).unwrap();
        assert_eq!(
            gr.config_snapshot()
                .string("filter.a.process")
                .map(|v| v.to_string()),
            None
        );
        assert_eq!(
            gr.config_snapshot()
                .string("filter.b.process")
                .map(|v| v.to_string()),
            Some("cat".to_string())
        );
        assert_eq!(
            gr.config_snapshot()
                .string("filter.c.process")
                .map(|v| v.to_string()),
            Some("cat".to_string())
        );

        let unrelated_filter = TestRepo::new("reroute-unrelated-filter");
        unrelated_filter.out(&["config", "filter.d.process", "cat"]);
        let before = gix::discover(&unrelated_filter.dir).unwrap();
        assert_eq!(
            before
                .config_snapshot()
                .string("filter.d.process")
                .map(|v| v.to_string()),
            Some("cat".to_string())
        );
        let after = discover_for_status(&unrelated_filter.dir).unwrap();
        assert_eq!(
            after
                .config_snapshot()
                .string("filter.d.process")
                .map(|v| v.to_string()),
            Some("cat".to_string())
        );
    }

    fn filter_pkt(bytes: &mut Vec<u8>, payload: &[u8]) {
        bytes.extend_from_slice(format!("{:04x}", payload.len() + 4).as_bytes());
        bytes.extend_from_slice(payload);
    }

    fn filter_server_bytes(output: &[u8], requests: usize) -> Vec<u8> {
        let mut bytes = Vec::new();
        for line in [b"git-filter-server\n".as_slice(), b"version=2\n"] {
            filter_pkt(&mut bytes, line);
        }
        bytes.extend_from_slice(b"0000");
        filter_pkt(&mut bytes, b"capability=clean\n");
        bytes.extend_from_slice(b"0000");
        for _ in 0..requests {
            filter_pkt(&mut bytes, b"status=success\n");
            bytes.extend_from_slice(b"0000");
            filter_pkt(&mut bytes, output);
            bytes.extend_from_slice(b"0000");
            filter_pkt(&mut bytes, b"status=success\n");
            bytes.extend_from_slice(b"0000");
        }
        bytes
    }

    fn configure_filter(repo: &TestRepo, process: &str, clean: &str) {
        repo.out(&["config", "filter.tgproc.process", process]);
        repo.out(&["config", "filter.tgproc.clean", clean]);
        repo.out(&["config", "filter.tgproc.required", "true"]);
    }

    #[test]
    fn worktree_diffs_over_filtered_files_spawn_one_filter_process() {
        if !cfg!(target_os = "linux") || !thegn_core::util::have("sh") {
            return;
        }
        let repo = TestRepo::new("filter-process-wire-reuse");
        let files = ["a.dat", "b.dat", "c.dat"];
        for path in files {
            std::fs::write(repo.dir.join(path), "base\n").unwrap();
        }
        std::fs::write(repo.dir.join(".gitattributes"), "*.dat filter=tgproc\n").unwrap();
        repo.out(&["add", "a.dat", "b.dat", "c.dat", ".gitattributes"]);
        repo.out(&["-c", "commit.gpgsign=false", "commit", "-q", "-m", "seed"]);

        let script_dir = tempfile::tempdir().unwrap();
        let canned = script_dir.path().join("server-bytes");
        let marker = script_dir.path().join("spawn-marker");
        let clean_marker = script_dir.path().join("clean-marker");
        std::fs::write(
            &canned,
            filter_server_bytes(b"cleaned\ncanned\nthird\n", 12),
        )
        .unwrap();
        let process = format!(
            "sh -c 'echo x >> \"$1\"; cat \"$2\"; exec cat >/dev/null' sh {} {}",
            marker.display(),
            canned.display()
        );
        let clean = format!("tee -a {}", clean_marker.display());
        configure_filter(&repo, &process, &clean);

        let before = own_children().len();
        for round in 0..4 {
            for path in files {
                std::fs::write(
                    repo.dir.join(path),
                    format!("raw-round-{round}-{}\n", path.len()),
                )
                .unwrap();
            }
            let entries = diff_entries(&repo.dir, "HEAD").expect("native filtered diff");
            for path in files {
                let entry = entries.iter().find(|entry| entry.path == path).unwrap();
                assert_eq!((entry.added, entry.deleted), (3, 1));
            }
        }
        assert_eq!(std::fs::read_to_string(&marker).unwrap().lines().count(), 1);
        assert!(
            !clean_marker.exists(),
            "one-shot clean filter ran on routed data"
        );
        assert!(!own_children().iter().any(|(state, _)| state == "Z"));
        crate::git::filter_process::registry::global().shutdown_all();
        assert!(
            own_children().len() <= before,
            "filter child was not reaped"
        );
    }

    #[test]
    fn broken_filter_process_falls_back_to_one_shot_clean() {
        if !thegn_core::util::have("sh") {
            return;
        }
        let repo = TestRepo::new("filter-process-wire-fallback");
        std::fs::write(repo.dir.join("tracked.dat"), "base\n").unwrap();
        std::fs::write(
            repo.dir.join(".gitattributes"),
            "tracked.dat filter=tgproc\n",
        )
        .unwrap();
        repo.out(&["add", "tracked.dat", ".gitattributes"]);
        repo.out(&["-c", "commit.gpgsign=false", "commit", "-q", "-m", "seed"]);
        std::fs::write(repo.dir.join("tracked.dat"), "changed\nwith two\nlines\n").unwrap();
        let expected = cli_totals(&repo, "HEAD");
        let script_dir = tempfile::tempdir().unwrap();
        let marker = script_dir.path().join("spawn-marker");
        let clean_marker = script_dir.path().join("clean-marker");
        let process = format!("sh -c 'echo x >> \"$1\"; exec cat' sh {}", marker.display());
        let clean = format!("tee -a {}", clean_marker.display());
        configure_filter(&repo, &process, &clean);
        let before = own_children().len();
        for _ in 0..3 {
            let entries = diff_entries(&repo.dir, "HEAD").unwrap();
            assert_eq!(super::super::typed_totals(Ok(&entries)), expected);
        }
        assert_eq!(std::fs::read_to_string(marker).unwrap().lines().count(), 1);
        assert!(clean_marker.exists(), "one-shot clean fallback did not run");
        assert!(own_children().len() <= before);
    }

    #[test]
    fn status_walks_over_filtered_files_spawn_one_filter_process() {
        if !cfg!(target_os = "linux") || !thegn_core::util::have("sh") {
            return;
        }
        let repo = TestRepo::new("filter-status-process-reuse");
        let files = ["a.dat", "b.dat", "c.dat"];
        for path in files {
            std::fs::write(repo.dir.join(path), "base\n").unwrap();
        }
        std::fs::write(repo.dir.join(".gitattributes"), "*.dat filter=tgproc\n").unwrap();
        repo.out(&["add", "a.dat", "b.dat", "c.dat", ".gitattributes"]);
        repo.out(&["-c", "commit.gpgsign=false", "commit", "-q", "-m", "seed"]);

        let script_dir = tempfile::tempdir().unwrap();
        let canned = script_dir.path().join("server-bytes");
        let marker = script_dir.path().join("spawn-marker");
        let clean_marker = script_dir.path().join("clean-marker");
        std::fs::write(&canned, filter_server_bytes(b"base\n", 16)).unwrap();
        let process = format!(
            "sh -c 'echo x >> \"$1\"; cat \"$2\"; exec cat >/dev/null' sh {} {}",
            marker.display(),
            canned.display()
        );
        configure_filter(
            &repo,
            &process,
            &format!("tee -a {}", clean_marker.display()),
        );

        let before = own_children().len();
        for raw in ["axse\n", "bxse\n", "cxse\n", "dxse\n"] {
            for path in files {
                std::fs::write(repo.dir.join(path), raw).unwrap();
            }
            assert!(
                !crate::git::GitBackend::is_dirty(&crate::git::GixGit::new(), &repo.loc()).unwrap()
            );
        }
        assert_eq!(std::fs::read_to_string(marker).unwrap().lines().count(), 1);
        assert!(
            !clean_marker.exists(),
            "one-shot clean filter ran on routed status"
        );
        assert!(!own_children().iter().any(|(state, _)| state == "Z"));
        crate::git::filter_process::registry::global().shutdown_all();
        assert!(
            own_children().len() <= before,
            "filter child was not reaped"
        );
    }

    #[test]
    fn large_status_route_streams_clean_verification_without_a_whole_file_read() {
        if !cfg!(target_os = "linux") || !thegn_core::util::have("sh") {
            return;
        }
        let repo = TestRepo::new("filter-status-streaming-verify");
        std::fs::write(repo.dir.join("tracked.dat"), "base\n").unwrap();
        std::fs::write(
            repo.dir.join(".gitattributes"),
            "tracked.dat filter=tgproc\n",
        )
        .unwrap();
        repo.out(&["add", "tracked.dat", ".gitattributes"]);
        repo.out(&["-c", "commit.gpgsign=false", "commit", "-q", "-m", "seed"]);
        repo.out(&["config", "core.bigFileThreshold", "1"]);
        std::fs::write(repo.dir.join("tracked.dat"), "axse\n").unwrap();

        let script_dir = tempfile::tempdir().unwrap();
        let canned = script_dir.path().join("server-bytes");
        let marker = script_dir.path().join("spawn-marker");
        std::fs::write(&canned, filter_server_bytes(b"base\n", 1)).unwrap();
        let process = format!(
            "sh -c 'echo x >> \"$1\"; cat \"$2\"; exec cat >/dev/null' sh {} {}",
            marker.display(),
            canned.display()
        );
        configure_filter(&repo, &process, "cat");

        let discovered = gix::discover(&repo.dir).unwrap();
        let (status_repo, mut status_route) = super::routed_status(discovered).unwrap();
        let mut route = status_route.take().unwrap();
        let items = status_repo
            .status(gix::progress::Discard)
            .unwrap()
            .untracked_files(gix::status::UntrackedFiles::None)
            .into_iter(None)
            .unwrap();
        let mut kept = None;
        for item in items {
            let item = item.unwrap();
            if item.location().to_vec() == b"tracked.dat" {
                kept = Some(route.keep(&item).unwrap());
            }
        }
        assert_eq!(kept, Some(false), "the clean filter matches the index blob");
        assert_eq!(std::fs::read_to_string(marker).unwrap().lines().count(), 1);
    }

    /// A large same-size candidate whose `filter` attribute does not select a
    /// routed process driver is kept as gix reported it, without a
    /// `git hash-object` child re-reading the whole file. The path's own
    /// one-shot clean filter is the witness: gix's comparison runs it once,
    /// and a hash-object child would run it a second time.
    #[test]
    fn large_unrouted_status_candidate_is_kept_without_a_hash_object_child() {
        if !cfg!(target_os = "linux") || !thegn_core::util::have("sh") {
            return;
        }
        let repo = TestRepo::new("filter-status-unrouted-large");
        std::fs::write(repo.dir.join("plain.bin"), "base\n").unwrap();
        std::fs::write(
            repo.dir.join(".gitattributes"),
            "plain.bin filter=tgplain\n",
        )
        .unwrap();
        repo.out(&["add", "plain.bin", ".gitattributes"]);
        repo.out(&["-c", "commit.gpgsign=false", "commit", "-q", "-m", "seed"]);
        repo.out(&["config", "core.bigFileThreshold", "1"]);
        std::fs::write(repo.dir.join("plain.bin"), "axse\n").unwrap();

        let script_dir = tempfile::tempdir().unwrap();
        let clean_marker = script_dir.path().join("clean-marker");
        // A one-shot, non-required driver: never routed through the registry.
        repo.out(&[
            "config",
            "filter.tgplain.clean",
            &format!("tee -a {}", clean_marker.display()),
        ]);
        // An unrelated required process driver, so the status route exists.
        configure_filter(&repo, "cat", "cat");

        let discovered = gix::discover(&repo.dir).unwrap();
        let (status_repo, mut status_route) = super::routed_status(discovered).unwrap();
        let mut route = status_route.take().unwrap();
        let items = status_repo
            .status(gix::progress::Discard)
            .unwrap()
            .untracked_files(gix::status::UntrackedFiles::None)
            .into_iter(None)
            .unwrap();
        let mut kept = None;
        for item in items {
            let item = item.unwrap();
            if item.location().to_vec() == b"plain.bin" {
                kept = Some(route.keep(&item).unwrap());
            }
        }
        assert_eq!(kept, Some(true), "gix's own comparison stands");
        let clean_runs = std::fs::read_to_string(&clean_marker)
            .map(|ran| ran.lines().count())
            .unwrap_or(0);
        assert_eq!(
            clean_runs, 1,
            "only gix's comparison may clean an unrouted candidate; a second run is a hash-object child"
        );
    }

    #[test]
    fn worktree_diff_status_walk_routes_same_size_edits() {
        if !cfg!(target_os = "linux") || !thegn_core::util::have("sh") {
            return;
        }
        let repo = TestRepo::new("filter-status-diff-reuse");
        let files = ["a.dat", "b.dat", "c.dat"];
        for path in files {
            std::fs::write(repo.dir.join(path), "base\n").unwrap();
        }
        std::fs::write(repo.dir.join(".gitattributes"), "*.dat filter=tgproc\n").unwrap();
        repo.out(&["add", "a.dat", "b.dat", "c.dat", ".gitattributes"]);
        repo.out(&["-c", "commit.gpgsign=false", "commit", "-q", "-m", "seed"]);

        let script_dir = tempfile::tempdir().unwrap();
        let canned = script_dir.path().join("server-bytes");
        let marker = script_dir.path().join("spawn-marker");
        let clean_marker = script_dir.path().join("clean-marker");
        std::fs::write(
            &canned,
            filter_server_bytes(b"cleaned\ncanned\nthird\n", 32),
        )
        .unwrap();
        let process = format!(
            "sh -c 'echo x >> \"$1\"; cat \"$2\"; exec cat >/dev/null' sh {} {}",
            marker.display(),
            canned.display()
        );
        configure_filter(
            &repo,
            &process,
            &format!("tee -a {}", clean_marker.display()),
        );
        for round in ["xase\n", "xbse\n", "xcse\n", "xdse\n"] {
            for path in files {
                std::fs::write(repo.dir.join(path), round).unwrap();
            }
            let entries = diff_entries(&repo.dir, "HEAD").expect("native filtered diff");
            for path in files {
                let entry = entries.iter().find(|entry| entry.path == path).unwrap();
                assert_eq!((entry.added, entry.deleted), (3, 1));
            }
        }
        assert_eq!(std::fs::read_to_string(marker).unwrap().lines().count(), 1);
        assert!(
            !clean_marker.exists(),
            "one-shot clean filter ran on routed status"
        );
        assert!(!own_children().iter().any(|(state, _)| state == "Z"));
        crate::git::filter_process::registry::global().shutdown_all();
    }

    #[test]
    fn routed_status_falls_back_to_one_shot_clean() {
        if !cfg!(target_os = "linux") || !thegn_core::util::have("sh") {
            return;
        }
        let repo = TestRepo::new("filter-status-one-shot-fallback");
        std::fs::write(repo.dir.join("tracked.dat"), "base\n").unwrap();
        std::fs::write(
            repo.dir.join(".gitattributes"),
            "tracked.dat filter=tgproc\n",
        )
        .unwrap();
        repo.out(&["add", "tracked.dat", ".gitattributes"]);
        repo.out(&["-c", "commit.gpgsign=false", "commit", "-q", "-m", "seed"]);
        let script_dir = tempfile::tempdir().unwrap();
        let marker = script_dir.path().join("spawn-marker");
        let clean_marker = script_dir.path().join("clean-marker");
        let process = format!("sh -c 'echo x >> \"$1\"; exec cat' sh {}", marker.display());
        configure_filter(
            &repo,
            &process,
            &format!("tee -a {}", clean_marker.display()),
        );
        let before = own_children().len();
        for content in ["bXse\n", "base\n", "base\n"] {
            std::fs::write(repo.dir.join("tracked.dat"), content).unwrap();
            assert_eq!(
                crate::git::GitBackend::is_dirty(&crate::git::GixGit::new(), &repo.loc()).unwrap(),
                content != "base\n"
            );
        }
        assert!(clean_marker.exists(), "one-shot clean fallback did not run");
        assert_eq!(std::fs::read_to_string(marker).unwrap().lines().count(), 1);
        crate::git::filter_process::registry::global().shutdown_all();
        assert!(
            own_children().len() <= before,
            "filter child was not reaped"
        );
    }

    #[test]
    fn routed_status_is_a_no_op_without_persistent_sections() {
        let plain = TestRepo::new("filter-status-noop");
        let isolated = gix::open_opts(&plain.dir, gix::open::Options::isolated()).unwrap();
        let (_, route) = routed_status(isolated).unwrap();
        assert!(route.is_none());

        let non_required = TestRepo::new("filter-status-non-required");
        non_required.out(&["config", "filter.tgoptional.process", "cat"]);
        non_required.out(&["config", "filter.tgoptional.clean", "cat"]);
        let isolated = gix::open_opts(&non_required.dir, gix::open::Options::isolated()).unwrap();
        let (repo, route) = routed_status(isolated).unwrap();
        assert!(route.is_none());
        assert_eq!(
            repo.config_snapshot()
                .string("filter.tgoptional.process")
                .unwrap()
                .to_string(),
            "cat"
        );
        assert_eq!(
            repo.config_snapshot()
                .string("filter.tgoptional.clean")
                .unwrap()
                .to_string(),
            "cat"
        );
    }

    /// gix's `FastEq` rules, except that index sizes are compared as git
    /// does, after truncating the worktree length to 32 bits (THE-3432).
    #[test]
    fn size_differs_matches_git_truncated_size_rule() {
        const FOUR_GIB: u64 = 1 << 32;
        let cases = [
            (4, false, 5, true),
            (4, false, 4, false),
            (0, false, 5, false),
            (0, true, 5, true),
            (0, true, 0, false),
            // The index stores `st_size` truncated to u32.
            (4, false, FOUR_GIB + 4, false),
            (4, false, FOUR_GIB + 5, true),
            (0, true, FOUR_GIB, false),
        ];
        for (entry_size, empty_blob, len, expected) in cases {
            assert_eq!(
                super::status_route::size_differs(entry_size, empty_blob, len),
                expected
            );
        }
    }

    /// Unrouted candidates beyond the whole-file buffer are kept as gix
    /// reported them, except above `u32::MAX` where gix's full-width size
    /// shortcut can report a modification from a wrapped index size alone.
    #[test]
    fn unrouted_streaming_verification_covers_wrapped_sizes() {
        use super::status_route::needs_streaming_verification;
        const FOUR_GIB: u64 = 1 << 32;
        assert!(!needs_streaming_verification(false, 10));
        assert!(needs_streaming_verification(true, 10));
        assert!(!needs_streaming_verification(false, u64::from(u32::MAX)));
        assert!(needs_streaming_verification(false, FOUR_GIB));
        assert!(!super::status_route::size_differs(4, false, FOUR_GIB + 4));
        assert!(needs_streaming_verification(false, FOUR_GIB + 4));
        assert!(needs_streaming_verification(true, FOUR_GIB + 4));
    }

    /// Large candidates always take the streaming route beyond the bounded
    /// whole-file buffer, even when Git's configured threshold is raised.
    #[test]
    fn huge_status_candidates_respect_the_large_file_threshold() {
        use super::status_route::may_clean_whole;
        const FOUR_GIB: u64 = 1 << 32;
        assert!(may_clean_whole(10, 0));
        assert!(!may_clean_whole(10, 1));
        assert!(!may_clean_whole(u64::from(u32::MAX), 512 << 20));
        assert!(!may_clean_whole(FOUR_GIB + 4, 512 << 20));
        assert!(!may_clean_whole(FOUR_GIB + 4, 8 * FOUR_GIB));
        assert!(!may_clean_whole(FOUR_GIB + 4, 0));
    }
}
