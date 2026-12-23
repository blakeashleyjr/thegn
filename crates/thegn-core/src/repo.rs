//! Repo / main-worktree resolution from a directory's git context, and repo
//! discovery for the workspace picker. Self-healing across session
//! resurrection (git is the source of truth; the DB is only a cache).

use crate::config::Config;
use crate::git_memo;
use crate::identity::{ExactPath, IdentityError, RepositoryId};
use crate::store::WorkspaceStore;
use crate::util;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use walkdir::WalkDir;

const MAX_GIT_IDENTITY_OUTPUT: usize = crate::git_run::IDENTITY_STDOUT_CAP;

/// Resolve Git's canonical common directory as an exact, bounded path.
///
/// Repository identity is intentionally tied to this directory rather than a
/// remote URL or basename. Moving the common directory therefore changes the
/// [`RepositoryId`] and requires an explicit trusted-overlay migration.
pub fn canonical_common_dir(root: &Path) -> Result<ExactPath, IdentityError> {
    let output = util::git_stdout_bounded(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        MAX_GIT_IDENTITY_OUTPUT,
    )
    .map_err(|error| {
        tracing::debug!(
            target: "thegn::repo",
            %error,
            "git identity probe failed"
        );
        IdentityError::GitProbeFailed {
            operation: "rev-parse --git-common-dir",
        }
    })?;
    let raw = trim_git_line(&output).ok_or(IdentityError::GitProbeFailed {
        operation: "empty git common directory",
    })?;
    let path = ExactPath::from_git_bytes(raw)?;
    let canonical =
        std::fs::canonicalize(path.as_path()).map_err(|_| IdentityError::GitProbeFailed {
            operation: "canonicalize git common directory",
        })?;
    ExactPath::from_path(&canonical)
}

/// Construct the canonical repository identity without consulting SQLite.
pub fn repository_id(root: &Path) -> Result<RepositoryId, IdentityError> {
    RepositoryId::from_common_dir(&canonical_common_dir(root)?)
}

fn trim_git_line(output: &[u8]) -> Option<&[u8]> {
    let end = output
        .len()
        .checked_sub(1)
        .filter(|&end| output[end] == b'\n')?;
    // Windows Git may write a CRLF record terminator through the text-mode
    // stdout stream. On Unix, CR can be part of the native filename.
    #[cfg(windows)]
    let end = if end > 0 && output[end - 1] == b'\r' {
        end - 1
    } else {
        end
    };
    (end > 0).then_some(&output[..end])
}

/// Best effort; failures are logged at debug; use the `_checked` variant when
/// failure must be distinguished. Toplevel of the working tree containing
/// `dir`.
pub fn toplevel(dir: &Path) -> Option<PathBuf> {
    match toplevel_checked(dir) {
        Ok(root) => Some(root),
        Err(error) => {
            tracing::debug!(
                target: "thegn::repo",
                dir = %dir.display(),
                %error,
                "could not read git toplevel"
            );
            None
        }
    }
}

/// Toplevel of the working tree containing `dir`, preserving Git probe errors.
pub fn toplevel_checked(dir: &Path) -> Result<PathBuf, String> {
    let cancel = AtomicBool::new(false);
    let output = crate::git_run::git_run(
        dir,
        &["rev-parse", "--show-toplevel"],
        &crate::git_run::GitPolicy::read(Duration::from_secs(60)),
        &cancel,
    );
    let bytes = match output {
        crate::git_run::GitOutcome::Ok(bytes) => bytes,
        other => {
            return Err(format!(
                "could not read git toplevel in {}: {other}",
                dir.display()
            ));
        }
    };
    let path_bytes = trim_git_line(&bytes).ok_or_else(|| {
        format!(
            "could not read git toplevel in {}: Git returned empty output",
            dir.display()
        )
    })?;
    #[cfg(unix)]
    {
        util::path_from_git_bytes(path_bytes).ok_or_else(|| {
            format!(
                "could not read git toplevel in {}: Git returned empty output",
                dir.display()
            )
        })
    }
    #[cfg(not(unix))]
    {
        String::from_utf8(path_bytes.to_vec())
            .map(PathBuf::from)
            .map_err(|_| {
                format!(
                    "could not read git toplevel in {}: Git output is not valid UTF-8",
                    dir.display()
                )
            })
    }
}

/// One path Git printed on a line of its own, kept byte-exact: only the line
/// terminator is removed, so a non-UTF-8 name or one with trailing spaces
/// survives. `None` for an empty line.
fn git_path_line(output: &[u8]) -> Option<PathBuf> {
    trim_git_line(output).and_then(util::path_from_git_bytes)
}

/// The worktree root owning `cwd` — the "connect to root" resolver: from any
/// nested directory (a shell pane deep in a subdir), find the git worktree it
/// belongs to (`rev-parse --show-toplevel` from that dir). The result is
/// canonicalized so it compares equal to registered workspace/worktree paths
/// even when `cwd` came from a `/proc/<pid>/cwd` readlink or a symlinked
/// checkout. `None` when `cwd` is not inside any git worktree.
pub fn worktree_root_for_cwd(cwd: &Path) -> Option<PathBuf> {
    if !cwd.is_dir() {
        return None;
    }
    let root = toplevel(cwd)?;
    Some(std::fs::canonicalize(&root).unwrap_or(root))
}

/// The MAIN worktree root for `dir`'s repo — climb out of any linked worktree
/// so we never create worktrees-of-worktrees. None if `dir` isn't in a repo.
///
/// A worktree root (`<dir>/.git` exists) is answered from the git admin files
/// without a subprocess (see [`main_worktree_from_files`]); anything else (a
/// subdirectory, a bare repo, a layout the file reader does not model) asks
/// `git rev-parse`. Either way the answer is memoised per path under a stat
/// fingerprint of `<dir>/.git` (and, for a linked worktree, the `commondir`
/// file it points through), so the idle hydration tick does not redo work for
/// an answer that cannot have changed (THE-718). A path with no `.git` entry
/// cannot be fingerprinted and still spawns every call, as before.
pub fn main_worktree(dir: &Path) -> Option<PathBuf> {
    git_memo::memoised_checked(
        &MAIN_WORKTREE_MEMO,
        MAIN_WORKTREE_MEMO_CAP,
        dir,
        git_memo::fingerprint(dir),
        || main_worktree_checked(dir),
    )
}

/// [`main_worktree`]'s memoised answer for `dir`, without ever spawning git:
/// `Some(answer)` when a previous [`main_worktree`] call stored one under the
/// path's current fingerprint, `None` on a miss. Only stats/reads the `.git`
/// entry, so it is safe on the host event loop.
pub fn main_worktree_memoised(dir: &Path) -> Option<Option<PathBuf>> {
    git_memo::peek(&MAIN_WORKTREE_MEMO, dir, git_memo::fingerprint(dir))
}

static MAIN_WORKTREE_MEMO: Mutex<Option<git_memo::Memo<Option<PathBuf>>>> = Mutex::new(None);

/// Sized above the registry of a many-worktree install: hydration walks every
/// registry row of every workspace each pass, and a memo smaller than that
/// working set would evict each entry before it is asked for again.
const MAIN_WORKTREE_MEMO_CAP: usize = 8192;

/// The answer plus whether it is memoisable: a git that could not be spawned is
/// transient (EAGAIN/EMFILE under load) and must not be remembered; a non-zero
/// exit is deterministic for the fingerprinted inputs and may be.
fn main_worktree_checked(dir: &Path) -> (Option<PathBuf>, bool) {
    if let Some(root) = main_worktree_from_files(dir) {
        return (Some(root), true);
    }
    // `git -C` on a path that does not exist fails without telling us more.
    if std::fs::metadata(dir).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return (None, true);
    }
    main_worktree_from_git(dir)
}

/// `git rev-parse --git-common-dir` for inputs the file reader cannot answer.
fn main_worktree_from_git(dir: &Path) -> (Option<PathBuf>, bool) {
    const ARGS: [&str; 3] = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
    let cancel = AtomicBool::new(false);
    let outcome = crate::git_run::git_run(
        dir,
        &ARGS,
        &crate::git_run::GitPolicy {
            deadline: crate::git_run::IDENTITY_DEADLINE,
            stdout_cap: crate::git_run::IDENTITY_STDOUT_CAP,
            stderr_tail: 16 * 1024,
            empty_ok: true,
        },
        &cancel,
    );
    let bytes = match outcome {
        crate::git_run::GitOutcome::Ok(bytes) => bytes,
        crate::git_run::GitOutcome::EmptyOk => Vec::new(),
        crate::git_run::GitOutcome::Spawn(_)
        | crate::git_run::GitOutcome::Supervise(_)
        | crate::git_run::GitOutcome::Timeout
        | crate::git_run::GitOutcome::Cancelled
        | crate::git_run::GitOutcome::OutputLimit(_) => return (None, false),
        crate::git_run::GitOutcome::Exit { .. } | crate::git_run::GitOutcome::EmptyRefused => {
            return (None, true);
        }
    };
    let Some(common) = git_path_line(&bytes) else {
        return (None, true);
    };
    (Some(root_of_common_dir(common)), true)
}

/// Normal repo: ".../.git" -> parent is the main worktree.
/// Bare repo (or a submodule's module dir): the common dir is the repo itself.
fn root_of_common_dir(common: PathBuf) -> PathBuf {
    if common.file_name().is_some_and(|n| n == ".git")
        && let Some(parent) = common.parent()
    {
        return parent.to_path_buf();
    }
    common
}

/// What `git rev-parse --path-format=absolute --git-common-dir` would answer
/// for a worktree root, read from the admin files without spawning git:
/// `<dir>/.git` as a directory is the common dir; a `.git` file names the
/// per-worktree git dir, whose `commondir` file points at the common dir (a
/// submodule's git dir has none and is its own common dir). The result is
/// canonicalised, as git's absolute path format is. `None` when `<dir>/.git`
/// is absent or the layout is not one git would accept (no `HEAD`, no
/// `objects`/`refs` in the common dir), so the caller asks git instead of
/// guessing.
pub fn main_worktree_from_files(dir: &Path) -> Option<PathBuf> {
    let gitdir = git_memo::git_dir(dir)?;
    if !gitdir.join("HEAD").is_file() {
        return None;
    }
    let common = if gitdir == dir.join(".git") {
        gitdir
    } else {
        match git_memo::read_metadata_text(&gitdir.join("commondir")) {
            Ok(text) => {
                let text = text.trim_end_matches(['\n', '\r']);
                if text.is_empty() {
                    return None;
                }
                let target = Path::new(text);
                if target.is_absolute() {
                    target.to_path_buf()
                } else {
                    gitdir.join(target)
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // No `commondir`: this checkout (separate git dir or
                // submodule) is its own main worktree. Verify its admin dir
                // and return the working tree, not the admin directory path.
                let common = std::fs::canonicalize(&gitdir).ok()?;
                if !(common.join("objects").is_dir() && common.join("refs").is_dir()) {
                    return None;
                }
                return std::fs::canonicalize(dir).ok();
            }
            Err(_) => return None,
        }
    };
    let common = std::fs::canonicalize(common).ok()?;
    if !(common.join("objects").is_dir() && common.join("refs").is_dir()) {
        return None;
    }
    Some(root_of_common_dir(common))
}

/// Verified checkout roots whose trusted workspace bindings can apply to `dir`:
/// the canonical working tree containing `dir` and, for a linked worktree, its
/// canonical main checkout root. Reads only bounded regular Git metadata files
/// (no subprocess). `None` means a `.git` entry is present but its identity
/// cannot be verified from bounded metadata (non-regular/oversized/unreadable
/// metadata or an unmodelled admin layout), so callers must fail closed.
pub fn verified_checkout_roots(dir: &Path) -> Option<Vec<PathBuf>> {
    let start = std::fs::canonicalize(dir).ok()?;
    if !start.is_dir() {
        return None;
    }
    // Find the nearest checkout root containing `dir` by its `.git` entry.
    let mut cursor = Some(start.as_path());
    let mut checkout = None;
    while let Some(path) = cursor {
        match std::fs::symlink_metadata(path.join(".git")) {
            Ok(_) => {
                checkout = Some(path.to_path_buf());
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                cursor = path.parent();
            }
            Err(_) => return None,
        }
    }
    let Some(checkout) = checkout else {
        // Not inside a Git checkout: the canonical directory itself is the only
        // identity a path binding can name.
        return Some(vec![start]);
    };
    let dot_git = checkout.join(".git");
    let metadata = std::fs::metadata(&dot_git).ok()?;
    let mut roots = vec![checkout.clone()];
    if metadata.is_dir() {
        if !(dot_git.join("HEAD").is_file()
            && dot_git.join("objects").is_dir()
            && dot_git.join("refs").is_dir())
        {
            return None;
        }
    } else if metadata.is_file() {
        let content = git_memo::read_metadata_text(&dot_git).ok()?;
        let gitdir = git_memo::gitdir_from_dot_git_file(&checkout, &content)?;
        if !std::fs::metadata(&gitdir).ok()?.is_dir() || !gitdir.join("HEAD").is_file() {
            return None;
        }
        match git_memo::read_metadata_text(&gitdir.join("commondir")) {
            Ok(text) => {
                let text = text.trim_end_matches(['\n', '\r']);
                if text.is_empty() {
                    return None;
                }
                let target = Path::new(text);
                let common = if target.is_absolute() {
                    target.to_path_buf()
                } else {
                    gitdir.join(target)
                };
                let common = std::fs::canonicalize(common).ok()?;
                if !(common.join("objects").is_dir() && common.join("refs").is_dir()) {
                    return None;
                }
                let parent = common.parent()?;
                if common.file_name().is_some_and(|name| name == ".git") {
                    roots.push(parent.to_path_buf());
                } else {
                    // A common dir that is not `<main>/.git` cannot be mapped
                    // back to its checkout without guessing.
                    return None;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let common = std::fs::canonicalize(&gitdir).ok()?;
                if !(common.join("objects").is_dir() && common.join("refs").is_dir()) {
                    return None;
                }
            }
            Err(_) => return None,
        }
    } else {
        return None;
    }
    roots.sort();
    roots.dedup();
    Some(roots)
}

#[cfg(test)]
fn main_worktree_uncached(dir: &Path) -> Option<PathBuf> {
    main_worktree_checked(dir).0
}

/// Best effort; failures are logged at debug; use the `_checked` variant when
/// failure must be distinguished. Whether `dir` is a bare repository.
pub fn is_bare(dir: &Path) -> bool {
    match is_bare_checked(dir) {
        Ok(bare) => bare,
        Err(error) => {
            tracing::debug!(
                target: "thegn::repo",
                dir = %dir.display(),
                %error,
                "could not check repository type"
            );
            false
        }
    }
}

/// Whether `dir` is a bare repository, preserving Git probe errors.
pub fn is_bare_checked(dir: &Path) -> Result<bool, String> {
    let cancel = AtomicBool::new(false);
    let output = crate::git_run::git_run(
        dir,
        &["rev-parse", "--is-bare-repository"],
        &crate::git_run::GitPolicy::read(Duration::from_secs(60)),
        &cancel,
    );
    let text = output.into_text().map_err(|error| {
        format!(
            "could not check repository type in {}: {error}",
            dir.display()
        )
    })?;
    match text.trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        response => Err(format!(
            "could not check repository type in {}: unexpected response {response:?}",
            dir.display()
        )),
    }
}

/// Short repo name for tab names and worktree grouping.
pub fn repo_name(root: &Path) -> String {
    let top = toplevel(root).unwrap_or_else(|| root.to_path_buf());
    let base = top
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    base.strip_suffix(".git")
        .map(|s| s.to_string())
        .unwrap_or(base)
}

/// Short repo name derived purely from a repo *root* path — no git, no DB.
/// Use this for bulk listings (e.g. the sidebar inventory) where the paths are
/// already repo roots and spawning `git` per repo would be the bottleneck.
pub fn repo_name_from_path(root: &Path) -> String {
    let base = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    base.strip_suffix(".git")
        .map(|s| s.to_string())
        .unwrap_or(base)
}

/// A stable, globally-unique slug for a repo — the prefix of every tab that
/// belongs to it (`"{slug}/…"`). Tabs are scoped by this prefix.
///
/// The slug is assigned once and persisted (DB), with `-2`/`-3` suffixing when
/// two repos share a basename (e.g. two different `SCHOOL` checkouts), so their
/// tabs never collide. Same repo path always yields the same slug, so every call
/// site (tab creation, rename, resolve, sidebar grouping) stays consistent.
pub fn repo_slug(root: &Path) -> String {
    let base = {
        let s = util::slugify(&repo_name(root));
        if s.is_empty() { "repo".to_string() } else { s }
    };
    crate::db::Db::open()
        .ok()
        .and_then(|db| db.slug_for_repo(&root.to_string_lossy(), &base).ok())
        .unwrap_or(base)
}

/// Resolve a repo slug using a specific state database. This is for workers
/// whose caller already selected an isolated database path (notably tests and
/// alternate state profiles); it must not silently consult the default DB.
pub fn repo_slug_at(root: &Path, db_path: &Path) -> String {
    crate::db::Db::open_at(db_path)
        .map(|db| repo_slug_with(&db, root))
        .unwrap_or_else(|_| slug_base(&repo_name_from_path(root)))
}

/// Canonical slug for a repo via an existing DB handle — same contract as
/// [`repo_slug`] but without opening a second connection or spawning git
/// (the name is path-derived, so `root` must already be a repo root).
pub fn repo_slug_with(db: &crate::db::Db, root: &Path) -> String {
    let base = {
        let s = util::slugify(&repo_name_from_path(root));
        if s.is_empty() { "repo".to_string() } else { s }
    };
    // Callers run on the UI loop and the startup path: never wait on another
    // process's held write lock, fall back to the base and claim later.
    db.slug_for_repo_nowait(&root.to_string_lossy(), &base)
        .unwrap_or(base)
}

/// Tab name for a repo's main checkout (its "home" tab).
pub fn home_tab(slug: &str) -> String {
    format!("{slug}/home")
}

/// Tab name for a worktree of `slug` on `branch`: `"{slug}/{branch}"` with the
/// EXACT branch name (THE-516). It used to slugify the branch, so `feat/a`,
/// `feat-a` and `feat_a` all became `{slug}/feat-a` and shared one tab/DB key.
/// Branch names are already unique per repository, so the exact name is a
/// collision-free key; `split_tab` splits on the FIRST `/` (the slug never
/// contains one), so a branch containing `/` round-trips.
///
/// The one reserved name is `home`, which would alias [`home_tab`]. It is
/// escaped as `home~`: `~` can never appear in a Git ref name, so no real
/// branch produces that tab.
pub fn branch_tab(slug: &str, branch: &str) -> String {
    if branch == "home" {
        return format!("{slug}/home~");
    }
    format!("{slug}/{branch}")
}

/// [`repo_slug_with`] that refuses instead of falling back to the unsuffixed
/// basename (which would re-alias same-basename repositories). Nothing is
/// registered or routed under a fabricated identity. Path-derived name, no
/// Git, like [`repo_slug_with`].
pub fn repo_slug_with_checked(db: &crate::db::Db, root: &Path) -> anyhow::Result<String> {
    db.slug_for_repo(
        &root.to_string_lossy(),
        &slug_base(&repo_name_from_path(root)),
    )
}

/// [`repo_slug_with_checked`] for startup and the UI loop: a slug claim under
/// another process's held write lock fails at once instead of waiting out the
/// busy timeout. Existing slugs are a plain read.
pub fn repo_slug_with_checked_nowait(db: &crate::db::Db, root: &Path) -> anyhow::Result<String> {
    db.slug_for_repo_nowait(
        &root.to_string_lossy(),
        &slug_base(&repo_name_from_path(root)),
    )
}

fn slug_base(name: &str) -> String {
    let s = util::slugify(name);
    if s.is_empty() { "repo".to_string() } else { s }
}

/// Pure, git-free and DB-free prefill for a repository slug. This is the same
/// path-derived base that [`repo_slug_with_checked`] passes to `slug_for_repo`;
/// the DB may add a collision suffix when the repository is registered.
pub fn repo_slug_guess(root: &Path) -> String {
    slug_base(&repo_name_from_path(root))
}

/// A configured root broad enough that discovery may visit a large portion of
/// the filesystem. The picker uses the original configured spelling in its
/// warning row; no filesystem access or path canonicalization is involved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BroadRoot {
    pub path: String,
}

#[derive(Debug, PartialEq, Eq)]
struct ComparablePath {
    drive: Option<String>,
    absolute: bool,
    components: Vec<String>,
}

fn comparable_path(path: &str) -> ComparablePath {
    let has_drive =
        path.len() >= 2 && path.as_bytes()[0].is_ascii_alphabetic() && path.as_bytes()[1] == b':';
    let (drive, rest) = if has_drive {
        (
            Some(
                char::from(path.as_bytes()[0])
                    .to_ascii_lowercase()
                    .to_string(),
            ),
            &path[2..],
        )
    } else {
        (None, path)
    };
    let absolute = rest.starts_with('/') || rest.starts_with('\\');
    let components = rest
        .split(['/', '\\'])
        .filter(|component| !component.is_empty() && *component != ".")
        .map(str::to_owned)
        .collect();
    ComparablePath {
        drive,
        absolute,
        components,
    }
}

fn same_path_components(left: &ComparablePath, right: &ComparablePath) -> bool {
    left.drive == right.drive
        && left.absolute == right.absolute
        && left.components == right.components
}

/// Identify configured roots for which the bounded discovery scan deserves a
/// warning. A root is broad when it has fewer than two path components, is the
/// supplied home path, or is one of the conventional top-level mount roots.
/// Separators and Windows drive prefixes are handled as data, so this stays
/// platform-neutral and never resolves symlinks or touches the filesystem.
///
/// `Config::post_process_inner` expands a leading `~` in `repo_roots` before
/// the picker calls this function; this pure helper deliberately does not read
/// the ambient environment itself.
pub fn broad_roots(roots: &[String], home: Option<&Path>) -> Vec<BroadRoot> {
    let home = home.map(|path| comparable_path(&path.to_string_lossy()));
    roots
        .iter()
        .filter_map(|root| {
            let comparable = comparable_path(root);
            let top_level_mount = comparable.absolute
                && comparable.components.len() == 1
                && matches!(
                    comparable.components[0].as_str(),
                    "home" | "Users" | "mnt" | "media"
                );
            let is_home = home
                .as_ref()
                .is_some_and(|home| same_path_components(&comparable, home));
            (comparable.components.len() < 2 || is_home || top_level_mount)
                .then(|| BroadRoot { path: root.clone() })
        })
        .collect()
}

/// Discover git repos under the configured roots (parent dirs of a `.git`
/// directory). Skips worktrees (whose `.git` is a file). Sorted + deduped.
pub fn discover_repos(cfg: &Config) -> Vec<String> {
    let cancel = AtomicBool::new(false);
    let mut found = Vec::new();
    let report = discover_repos_bounded(cfg, DiscoveryBudget::default(), &cancel, |batch| {
        found.extend(batch);
        true
    });
    if report.truncated {
        crate::msg::warn(&format!(
            "repo discovery was truncated after visiting {} entries and finding {} repositories",
            report.visited_entries, report.repositories
        ));
    }
    found.sort();
    found.dedup();
    found
}

/// Hard limits for a repo-root walk. The CLI and picker share these defaults;
/// callers may lower them for deterministic bounded scans and tests.
#[derive(Debug, Clone, Copy)]
pub struct DiscoveryBudget {
    pub max_entries: usize,
    pub max_repositories: usize,
    pub max_path_bytes: usize,
    pub max_single_path_bytes: usize,
    pub max_elapsed: Duration,
    pub max_errors: usize,
    pub batch_size: usize,
}

impl Default for DiscoveryBudget {
    fn default() -> Self {
        Self {
            max_entries: 200_000,
            max_repositories: 20_000,
            max_path_bytes: 8 * 1024 * 1024,
            max_single_path_bytes: 16 * 1024,
            max_elapsed: Duration::from_secs(30),
            max_errors: 64,
            batch_size: 64,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DiscoveryReport {
    pub visited_entries: usize,
    pub repositories: usize,
    pub path_bytes: usize,
    pub traversal_errors: usize,
    pub missing_roots: usize,
    pub truncated: bool,
    pub cancelled: bool,
}

fn nested_roots(canonical_roots: &[PathBuf]) -> std::collections::HashSet<PathBuf> {
    canonical_roots
        .iter()
        .filter(|root| {
            canonical_roots
                .iter()
                .any(|other| root != &other && root.starts_with(other))
        })
        .cloned()
        .collect()
}

/// Bounded, cancellable discovery. `emit` receives batches no larger than the
/// budget and returns false when its consumer has gone away. A configured root
/// nested inside another is walked by its own walk; the enclosing walk skips
/// it, so repositories beneath it keep the nested root's spelling. Repositories
/// reached through unrelated spellings are deduplicated by filesystem identity
/// within one scan (first spelling wins).
pub fn discover_repos_bounded(
    cfg: &Config,
    budget: DiscoveryBudget,
    cancel: &AtomicBool,
    mut emit: impl FnMut(Vec<String>) -> bool,
) -> DiscoveryReport {
    fn prune(entry: &walkdir::DirEntry) -> bool {
        if entry.depth() == 0 {
            return false;
        }
        let name = entry.file_name().to_string_lossy();
        name.starts_with('.') || matches!(name.as_ref(), "node_modules" | "target")
    }
    let started = Instant::now();
    let mut report = DiscoveryReport::default();
    let mut batch = Vec::with_capacity(budget.batch_size.min(256));
    let mut roots = std::collections::HashSet::new();
    let mut seen_repos: std::collections::HashSet<String> = std::collections::HashSet::new();
    let canonical_roots: Vec<PathBuf> = cfg
        .repo_roots
        .iter()
        .filter_map(|root| std::fs::canonicalize(root).ok())
        .collect();
    let nested = nested_roots(&canonical_roots);
    for raw_root in &cfg.repo_roots {
        if cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            break;
        }
        let raw = Path::new(raw_root);
        if !raw.is_dir() {
            crate::msg::warn(&format!(
                "repo_roots: {} does not exist — skipping it",
                raw.display()
            ));
            report.missing_roots += 1;
            continue;
        }
        let root = match std::fs::canonicalize(raw) {
            Ok(root) => root,
            Err(_) => {
                report.traversal_errors += 1;
                if report.traversal_errors >= budget.max_errors {
                    report.truncated = true;
                    break;
                }
                continue;
            }
        };
        if !roots.insert(root.clone()) {
            continue;
        }
        let mut walker = WalkDir::new(raw)
            .max_depth(cfg.repo_scan_depth)
            .same_file_system(true)
            .follow_links(false)
            .into_iter();
        while let Some(item) = walker.next() {
            if cancel.load(Ordering::Relaxed) {
                report.cancelled = true;
                break;
            }
            if started.elapsed() >= budget.max_elapsed
                || report.visited_entries >= budget.max_entries
            {
                report.truncated = true;
                break;
            }
            let entry = match item {
                Ok(entry) => entry,
                Err(_) => {
                    report.traversal_errors += 1;
                    if report.traversal_errors >= budget.max_errors {
                        report.truncated = true;
                        break;
                    }
                    continue;
                }
            };
            report.visited_entries += 1;
            if !nested.is_empty()
                && entry.depth() > 0
                && entry.file_type().is_dir()
                && let Ok(rel) = entry.path().strip_prefix(raw)
                && nested.contains(&root.join(rel))
            {
                walker.skip_current_dir();
                continue;
            }
            if entry.file_type().is_dir()
                && entry.file_name() == ".git"
                && let Some(parent) = entry.path().parent()
            {
                let key = util::file_identity(parent)
                    .unwrap_or_else(|| format!("path:{}", parent.to_string_lossy()));
                if !seen_repos.insert(key) {
                    walker.skip_current_dir();
                    continue;
                }
                let path = parent.to_string_lossy().into_owned();
                let len = path.len();
                if len > budget.max_single_path_bytes
                    || report.path_bytes.saturating_add(len) > budget.max_path_bytes
                    || report.repositories >= budget.max_repositories
                {
                    report.truncated = true;
                    break;
                }
                report.repositories += 1;
                report.path_bytes += len;
                batch.push(path);
                if batch.len() >= budget.batch_size.max(1) && !emit(std::mem::take(&mut batch)) {
                    report.cancelled = true;
                    break;
                }
                // The repository has been recognized: never visit its Git object tree.
                walker.skip_current_dir();
                continue;
            }
            if entry.file_type().is_dir() && prune(&entry) {
                walker.skip_current_dir();
            }
        }
        if report.truncated || report.cancelled {
            break;
        }
    }
    if !batch.is_empty() && !report.cancelled && !cancel.load(Ordering::Relaxed) && !emit(batch) {
        report.cancelled = true;
    }
    report
}

/// Discover git repos under a single `root` (e.g. `$HOME`), depth-limited and
/// pruning hidden + heavy dirs so a deep home directory stays fast. A repo is a
/// dir containing a `.git` (dir or file); we don't descend into `.git`. Used by
/// the sidebar's "+ new workspace" fzf picker. Sorted + deduped.
pub fn discover_repos_in(root: &Path, max_depth: usize) -> Vec<String> {
    fn prune(e: &walkdir::DirEntry) -> bool {
        if e.depth() == 0 {
            return false;
        }
        let n = e.file_name().to_string_lossy();
        // Don't descend into .git, hidden dirs, or notorious build/cache dirs.
        n == ".git" || n.starts_with('.') || matches!(n.as_ref(), "node_modules" | "target")
    }
    let mut found: Vec<String> = Vec::new();
    if !root.is_dir() {
        return found;
    }
    for entry in WalkDir::new(root)
        .max_depth(max_depth)
        .into_iter()
        .filter_entry(|e| !prune(e))
        .filter_map(|e| e.ok())
    {
        if entry.file_type().is_dir() && entry.path().join(".git").exists() {
            found.push(entry.path().to_string_lossy().into_owned());
        }
    }
    found.sort();
    found.dedup();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("tg-repo-{}-{}", std::process::id(), name))
    }

    #[test]
    fn broad_roots_uses_componentwise_platform_neutral_rules() {
        let cases = [
            (vec!["/"], None, vec!["/"]),
            (vec!["//"], None, vec!["//"]),
            (vec!["/code/"], None, vec!["/code/"]),
            (vec!["code"], None, vec!["code"]),
            (vec!["code/repos"], None, Vec::new()),
            (vec!["/home"], None, vec!["/home"]),
            (vec!["/Users"], None, vec!["/Users"]),
            (vec!["/mnt"], None, vec!["/mnt"]),
            (vec!["/media"], None, vec!["/media"]),
            (vec!["/home/user/repos"], Some("/home/user/"), Vec::new()),
            // Config::post_process_inner expands `~` before this pure helper
            // is called, including a home path with a trailing separator.
            (
                vec!["/home/user/"],
                Some("/home/user/"),
                vec!["/home/user/"],
            ),
            (vec![r"C:\"], None, vec![r"C:\"]),
            (vec![r"C:\Users\"], None, vec![r"C:\Users\"]),
            (
                vec![r"C:\Users\me\repos"],
                Some(r"C:\Users\me\"),
                Vec::new(),
            ),
            (
                vec![r"C:\Users\me\"],
                Some(r"C:\Users\me"),
                vec![r"C:\Users\me\"],
            ),
        ];

        for (roots, home, expected) in cases {
            let root_debug = roots.clone();
            let home = home.map(Path::new);
            let flagged = broad_roots(
                &roots.into_iter().map(str::to_owned).collect::<Vec<_>>(),
                home,
            );
            let paths: Vec<&str> = flagged.iter().map(|root| root.path.as_str()).collect();
            assert_eq!(paths, expected, "roots={root_debug:?}, home={home:?}");
        }
    }

    fn git_ok(dir: &Path, args: &[&str]) {
        assert!(
            util::git_cmd(dir)
                .args([
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t"
                ])
                .args(args)
                .status()
                .unwrap()
                .success(),
            "git {args:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn repo_probes_keep_utf8_whitespace_and_record_terminators_exact() {
        use std::os::unix::ffi::OsStrExt;
        let scratch = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(scratch.path()).unwrap();
        for name in [b"repo " as &[u8], b"repo\n", b"repo\r"] {
            let repo = base.join(std::ffi::OsStr::from_bytes(name));
            std::fs::create_dir(&repo).unwrap();
            git_ok(&repo, &["init", "-q"]);
            let nested = repo.join("sub");
            std::fs::create_dir(&nested).unwrap();
            assert_eq!(toplevel_checked(&nested).unwrap(), repo, "{name:?}");
            assert_eq!(
                main_worktree_uncached(&nested),
                Some(repo.clone()),
                "{name:?}"
            );

            let mut bare_name = b"bare".to_vec();
            bare_name.extend_from_slice(name);
            let bare = base.join(std::ffi::OsStr::from_bytes(&bare_name));
            std::fs::create_dir(&bare).unwrap();
            git_ok(&bare, &["init", "--bare", "-q"]);
            assert_eq!(
                canonical_common_dir(&bare).unwrap().as_path(),
                bare.as_path(),
                "{name:?}"
            );
        }
        assert_eq!(git_path_line(b"\n"), None);
        assert_eq!(git_path_line(b"/a b \r\n"), Some(PathBuf::from("/a b \r")));
    }

    #[cfg(unix)]
    #[test]
    fn repo_probes_keep_non_utf8_paths_exact_when_supported() {
        use std::os::unix::ffi::OsStrExt;
        let scratch = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(scratch.path()).unwrap();
        let name = b"repo-\xff";
        let repo = base.join(std::ffi::OsStr::from_bytes(name));
        assert_eq!(
            git_path_line(b"/repo-\xff\n")
                .unwrap()
                .as_os_str()
                .as_bytes(),
            b"/repo-\xff"
        );
        match std::fs::create_dir(&repo) {
            Ok(()) => {}
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => return,
            Err(error) => panic!("unexpected scratch collision: {error}"),
        }
        git_ok(&repo, &["init", "-q"]);
        let nested = repo.join("sub");
        std::fs::create_dir(&nested).unwrap();
        assert_eq!(toplevel_checked(&nested).unwrap(), repo);
        assert_eq!(main_worktree_uncached(&nested), Some(repo));
    }

    #[test]
    fn checked_repo_probes_cover_bare_and_worktree_arms() {
        let scratch = tempfile::tempdir().unwrap();
        let worktree = scratch.path().join("worktree");
        std::fs::create_dir(&worktree).unwrap();
        git_ok(&worktree, &["init", "-q", "-b", "main"]);
        let bare = scratch.path().join("bare.git");
        std::fs::create_dir(&bare).unwrap();
        git_ok(&bare, &["init", "--bare", "-q"]);

        for (path, expected_bare) in [(&worktree, false), (&bare, true)] {
            assert_eq!(is_bare_checked(path).unwrap(), expected_bare);
        }
        assert_eq!(
            toplevel_checked(&worktree).unwrap(),
            std::fs::canonicalize(&worktree).unwrap()
        );

        let bogus = scratch.path().join("bogus");
        std::fs::create_dir(&bogus).unwrap();
        let error = is_bare_checked(&bogus).unwrap_err();
        assert!(error.contains("could not check repository type"), "{error}");
        let error = toplevel_checked(&bogus).unwrap_err();
        assert!(error.contains("could not read git toplevel"), "{error}");
    }

    #[test]
    fn lossy_repo_probes_delegate_for_subdirs_bare_repos_and_non_repos() {
        let scratch = tempfile::tempdir().unwrap();
        let worktree = scratch.path().join("worktree");
        std::fs::create_dir(&worktree).unwrap();
        git_ok(&worktree, &["init", "-q", "-b", "main"]);
        let nested = worktree.join("nested");
        std::fs::create_dir(&nested).unwrap();
        let expected = std::fs::canonicalize(&worktree).unwrap();
        assert_eq!(toplevel(&nested), Some(expected));
        assert!(!is_bare(&worktree));

        let bare = scratch.path().join("bare.git");
        std::fs::create_dir(&bare).unwrap();
        git_ok(&bare, &["init", "--bare", "-q"]);
        assert!(is_bare(&bare));

        let not_repo = scratch.path().join("not-repo");
        std::fs::create_dir(&not_repo).unwrap();
        assert_eq!(toplevel(&not_repo), None);
        assert!(!is_bare(&not_repo));
    }

    #[test]
    fn bounded_discovery_prunes_git_objects_and_reports_limits() {
        let root = tmp("bounded-discovery");
        std::fs::remove_dir_all(&root).unwrap_or(());
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".git/objects/pack")).unwrap();
        std::fs::create_dir_all(root.join(".hidden/hidden-repo/.git")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/vendor/.git")).unwrap();
        std::fs::create_dir_all(root.join("target/build/.git")).unwrap();
        let cfg = Config {
            repo_roots: vec![root.to_string_lossy().into_owned()],
            ..Config::default()
        };
        let mut batches = Vec::new();
        let report = discover_repos_bounded(
            &cfg,
            DiscoveryBudget {
                batch_size: 1,
                ..DiscoveryBudget::default()
            },
            &AtomicBool::new(false),
            |batch| {
                assert!(batch.len() <= 1, "batch exceeded requested bound");
                batches.extend(batch);
                true
            },
        );
        assert_eq!(batches, vec![repo.to_string_lossy().into_owned()]);
        assert!(
            report.visited_entries < 8,
            "the .git object descendants and pruned trees must not be visited: {report:?}"
        );
        assert!(!report.truncated);

        let mut with_missing_root = cfg.clone();
        with_missing_root.repo_roots.insert(
            0,
            root.with_extension("missing-root")
                .to_string_lossy()
                .into_owned(),
        );
        let errored = discover_repos_bounded(
            &with_missing_root,
            DiscoveryBudget::default(),
            &AtomicBool::new(false),
            |_| true,
        );
        assert_eq!(errored.traversal_errors, 0);
        assert_eq!(errored.missing_roots, 1);

        let alias = root.parent().unwrap().join("walk-alias");
        std::fs::create_dir_all(&alias).unwrap();
        let raw_root = alias.join("..").join(root.file_name().unwrap());
        let mut aliased_cfg = cfg.clone();
        aliased_cfg.repo_roots = vec![raw_root.to_string_lossy().into_owned()];
        let mut aliased = Vec::new();
        let alias_report = discover_repos_bounded(
            &aliased_cfg,
            DiscoveryBudget::default(),
            &AtomicBool::new(false),
            |batch| {
                aliased.extend(batch);
                true
            },
        );
        assert_eq!(
            aliased,
            vec![raw_root.join("repo").to_string_lossy().into_owned()],
            "canonical paths are dedupe keys only; results retain the configured root spelling"
        );
        assert!(!alias_report.truncated);
        std::fs::remove_dir_all(alias).unwrap();

        let limited = discover_repos_bounded(
            &cfg,
            DiscoveryBudget {
                max_entries: 1,
                ..DiscoveryBudget::default()
            },
            &AtomicBool::new(false),
            |_| true,
        );
        assert!(
            limited.truncated,
            "the walk must stop once the entry cap is reached"
        );

        let cancelled = AtomicBool::new(true);
        let stopped =
            discover_repos_bounded(&cfg, DiscoveryBudget::default(), &cancelled, |_| true);
        assert!(stopped.cancelled);
        assert_eq!(stopped.visited_entries, 0);

        for budget in [
            DiscoveryBudget {
                max_elapsed: Duration::ZERO,
                ..DiscoveryBudget::default()
            },
            DiscoveryBudget {
                max_repositories: 0,
                ..DiscoveryBudget::default()
            },
            DiscoveryBudget {
                max_path_bytes: 0,
                ..DiscoveryBudget::default()
            },
            DiscoveryBudget {
                max_single_path_bytes: 1,
                ..DiscoveryBudget::default()
            },
        ] {
            assert!(
                discover_repos_bounded(&cfg, budget, &AtomicBool::new(false), |_| true).truncated
            );
        }
        let consumer_gone = discover_repos_bounded(
            &cfg,
            DiscoveryBudget {
                batch_size: 1,
                ..DiscoveryBudget::default()
            },
            &AtomicBool::new(false),
            |_| false,
        );
        assert!(consumer_gone.cancelled);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn repo_slug_at_persists_to_the_supplied_database() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("same-name");
        std::fs::create_dir_all(&root).unwrap();
        let db_path = dir.path().join("isolated/thegn.db");
        let db = crate::db::Db::open_at(&db_path).unwrap();
        db.slug_for_repo("/another/same-name", "same-name").unwrap();

        assert_eq!(repo_slug_at(&root, &db_path), "same-name-2");
        assert_eq!(
            db.slug_for_repo(&root.to_string_lossy(), "same-name")
                .unwrap(),
            "same-name-2"
        );
        let bad = dir.path().join("dir-not-db");
        std::fs::create_dir_all(&bad).unwrap();
        assert_eq!(repo_slug_at(&root, &bad), "same-name");
    }

    #[test]
    fn main_worktree_memo_hit_skips_the_subprocess() {
        let root = tmp("mw-hit");
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        git_ok(&root, &["init", "-q"]);
        let memo = Mutex::new(None);
        let spawns = std::cell::Cell::new(0);
        let run = || {
            git_memo::memoised(&memo, 4, &root, || {
                spawns.set(spawns.get() + 1);
                main_worktree_uncached(&root)
            })
        };
        let first = run().expect("repo resolves");
        assert_eq!(run(), Some(first.clone()));
        assert_eq!(run(), Some(first));
        assert_eq!(spawns.get(), 1, "two hits must not spawn git");
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn main_worktree_memoised_never_spawns_and_sees_a_stored_answer() {
        let root = tmp("mw-peek");
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        git_ok(&root, &["init", "-q"]);
        assert_eq!(main_worktree_memoised(&root), None, "a miss stays a miss");
        assert_eq!(
            main_worktree_memoised(&root),
            None,
            "the peek itself stores nothing (no git ran)"
        );
        let answer = main_worktree(&root);
        assert!(answer.is_some());
        assert_eq!(main_worktree_memoised(&root), Some(answer));
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn main_worktree_linked_worktree_and_reuse_for_another_repo() {
        let base = tmp("mw-linked");
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&base);
        let a = base.join("a");
        let b = base.join("b");
        for d in [&a, &b] {
            std::fs::create_dir_all(d).unwrap();
            git_ok(d, &["init", "-q"]);
            git_ok(d, &["commit", "-q", "--allow-empty", "-m", "i"]);
        }
        let wt = base.join("wt");
        git_ok(
            &a,
            &["worktree", "add", "-q", "-b", "x", wt.to_str().unwrap()],
        );
        let canon = |p: PathBuf| std::fs::canonicalize(p).unwrap();
        assert_eq!(canon(main_worktree(&wt).unwrap()), canon(a.clone()));
        assert_eq!(canon(main_worktree(&wt).unwrap()), canon(a.clone()));
        // Remove the linked worktree and reuse its path for a different repo's
        // worktree: the answer must follow.
        git_ok(&a, &["worktree", "remove", "--force", wt.to_str().unwrap()]);
        assert_eq!(main_worktree(&wt), None, "gone path resolves to nothing");
        git_ok(
            &b,
            &["worktree", "add", "-q", "-b", "y", wt.to_str().unwrap()],
        );
        assert_eq!(canon(main_worktree(&wt).unwrap()), canon(b.clone()));
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn main_worktree_missing_path_is_retried_when_it_appears() {
        let base = tmp("mw-missing");
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&base);
        let p = base.join("later");
        assert_eq!(main_worktree(&p), None);
        assert_eq!(main_worktree(&p), None);
        std::fs::create_dir_all(&p).unwrap();
        git_ok(&p, &["init", "-q"]);
        assert!(main_worktree(&p).is_some(), "retried once the path exists");
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The file reader answers exactly what `git rev-parse --git-common-dir`
    /// does for worktree roots, and declines (so git is asked) for inputs it
    /// does not model.
    #[cfg(unix)]
    #[test]
    fn main_worktree_from_files_matches_git() {
        let scratch = tempfile::tempdir().unwrap();
        let base = scratch.path();
        let main = base.join("main");
        std::fs::create_dir_all(&main).unwrap();
        git_ok(&main, &["init", "-q"]);
        git_ok(&main, &["commit", "-q", "--allow-empty", "-m", "i"]);
        let linked = base.join("linked");
        git_ok(
            &main,
            &["worktree", "add", "-q", "-b", "x", linked.to_str().unwrap()],
        );
        let alias = base.join("alias");
        std::os::unix::fs::symlink(&linked, &alias).unwrap();
        let rel = base.join("rel");
        git_ok(
            &main,
            &["worktree", "add", "-q", "-b", "y", rel.to_str().unwrap()],
        );
        // A relative `gitdir:` line (as `--relative-paths` writes it).
        std::fs::write(rel.join(".git"), "gitdir: ../main/.git/worktrees/rel\n").unwrap();

        for dir in [&main, &linked, &alias, &rel] {
            let from_files = main_worktree_from_files(dir);
            assert!(from_files.is_some(), "no file answer for {}", dir.display());
            assert_eq!(
                from_files,
                main_worktree_from_git(dir).0,
                "file and git answers differ for {}",
                dir.display()
            );
        }

        // A subdirectory and a bare repo have no `.git` entry: git answers.
        let sub = main.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let bare = base.join("bare.git");
        std::fs::create_dir_all(&bare).unwrap();
        git_ok(&bare, &["init", "-q", "--bare"]);
        for dir in [&sub, &bare] {
            assert_eq!(main_worktree_from_files(dir), None);
            assert!(
                main_worktree(dir).is_some(),
                "git fallback for {}",
                dir.display()
            );
        }
        // A `.git` directory git would not accept is not guessed at.
        let fake = base.join("fake");
        std::fs::create_dir_all(fake.join(".git")).unwrap();
        assert_eq!(main_worktree_from_files(&fake), None);
    }

    #[test]
    fn main_worktree_git_fallback_records_one_bounded_spawn_at_its_callsite() {
        let _guard = crate::git_spawn_stats::TEST_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        crate::git_spawn_stats::reset_for_test();
        let dir = tempfile::tempdir().unwrap();
        git_ok(dir.path(), &["init", "-q"]);
        assert!(main_worktree_from_git(dir.path()).0.is_some());
        let entries = crate::git_spawn_stats::take_window();
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry.0.starts_with("repo.rs:") && entry.2 == "rev-parse")
                .map(|entry| entry.3)
                .sum::<u64>(),
            1
        );
    }

    #[test]
    fn worktree_root_for_cwd_resolves_nested_dir_to_root() {
        let root = tmp("root-resolve");
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&root);
        let nested = root.join("src/deep/inner");
        std::fs::create_dir_all(&nested).unwrap();
        assert!(util::git_cmd(&root).arg("init").status().unwrap().success());
        let resolved = worktree_root_for_cwd(&nested).expect("nested cwd resolves");
        assert_eq!(resolved, std::fs::canonicalize(&root).unwrap());
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn worktree_root_for_cwd_outside_any_worktree_is_none() {
        let dir = tmp("root-none");
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // /tmp is not a git repo; a plain dir resolves to nothing.
        assert_eq!(worktree_root_for_cwd(&dir), None);
        // A missing path resolves to nothing (no panic).
        assert_eq!(worktree_root_for_cwd(&dir.join("missing")), None);
        // best-effort: test cleanup: scratch removal must never fail the test
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repository_id_uses_git_common_dir_not_basename_or_symlink_alias() {
        let root = tmp("identity-root");
        let other = tmp("identity-other");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&other);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        assert!(util::git_cmd(&root).arg("init").status().unwrap().success());
        assert!(
            util::git_cmd(&other)
                .arg("init")
                .status()
                .unwrap()
                .success()
        );

        let first = repository_id(&root).unwrap();
        let second = repository_id(&other).unwrap();
        assert_ne!(
            first, second,
            "same basename roots must not share a repository ID"
        );

        #[cfg(unix)]
        {
            let alias = tmp("identity-root-alias");
            let _ = std::fs::remove_file(&alias);
            std::os::unix::fs::symlink(&root, &alias).unwrap();
            assert_eq!(
                first,
                repository_id(&alias).unwrap(),
                "a symlink alias must resolve to the same Git common-dir identity"
            );
            let _ = std::fs::remove_file(alias);
        }

        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(other);
    }

    #[test]
    fn branch_tabs_are_exact_and_never_alias() {
        let branches = [
            "feat/a", "feat-a", "feat_a", "FEAT-A", "修复", "home", "home~x",
        ];
        let tabs: Vec<String> = branches.iter().map(|b| branch_tab("app", b)).collect();
        for (i, t) in tabs.iter().enumerate() {
            assert!(tabs[i + 1..].iter().all(|u| u != t), "{t} aliased");
            assert_ne!(t, &home_tab("app"), "no branch aliases the home tab");
        }
        assert_eq!(branch_tab("app", "feat/a"), "app/feat/a");
        assert_eq!(branch_tab("app", "home"), "app/home~");
    }

    #[test]
    fn repo_slug_guess_is_the_pure_checked_slug_base() {
        assert_eq!(
            repo_slug_guess(Path::new("/x/My Repo.git")),
            slug_base("My Repo")
        );
        assert_eq!(repo_slug_guess(Path::new("/")), "repo");

        let db = crate::db::Db::open_memory().unwrap();
        let root = Path::new("/fresh/My Repo.git");
        assert_eq!(
            repo_slug_guess(root),
            repo_slug_with_checked(&db, root).unwrap()
        );
    }

    #[test]
    fn discovery_emits_a_repo_reached_through_a_symlinked_root_once() {
        #[cfg(unix)]
        {
            let base = tempfile::tempdir().unwrap();
            let repo = base.path().join("a/sub/r");
            std::fs::create_dir_all(repo.join(".git")).unwrap();
            let link = base.path().join("link");
            std::os::unix::fs::symlink(base.path().join("a/sub"), &link).unwrap();
            let cfg = Config {
                repo_roots: vec![
                    base.path().join("a").to_string_lossy().into_owned(),
                    link.to_string_lossy().into_owned(),
                ],
                repo_scan_depth: 4,
                ..Config::default()
            };
            let mut found = Vec::new();
            let report = discover_repos_bounded(
                &cfg,
                DiscoveryBudget::default(),
                &AtomicBool::new(false),
                |batch| {
                    found.extend(batch);
                    true
                },
            );

            // A nested configured root owns discovery of its subtree.
            assert_eq!(found, vec![link.join("r").to_string_lossy().into_owned()]);
            assert_eq!(report.repositories, 1);
        }
    }

    fn nested_root_fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let base = tempfile::tempdir().unwrap();
        let a = base.path().join("a");
        let sub = a.join("sub");
        let repo = sub.join("r");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        for index in 0..20 {
            std::fs::create_dir(sub.join(format!("d{index:02}"))).unwrap();
        }
        (base, a, sub, repo)
    }

    #[test]
    fn discovery_skips_the_walk_of_a_nested_root() {
        let (_base, a, sub, repo) = nested_root_fixture();
        let cfg = Config {
            repo_roots: vec![
                a.to_string_lossy().into_owned(),
                sub.to_string_lossy().into_owned(),
            ],
            repo_scan_depth: 4,
            ..Config::default()
        };
        let mut found = Vec::new();
        let report = discover_repos_bounded(
            &cfg,
            DiscoveryBudget::default(),
            &AtomicBool::new(false),
            |batch| {
                found.extend(batch);
                true
            },
        );

        assert_eq!(found, vec![repo.to_string_lossy().into_owned()]);
        assert_eq!(report.repositories, 1);
        assert_eq!(report.visited_entries, 25, "{report:?}");
    }

    #[test]
    fn discovery_nested_root_order_does_not_change_the_result() {
        let (_base, a, sub, repo) = nested_root_fixture();
        let cfg = Config {
            repo_roots: vec![
                sub.to_string_lossy().into_owned(),
                a.to_string_lossy().into_owned(),
            ],
            repo_scan_depth: 4,
            ..Config::default()
        };
        let mut found = Vec::new();
        let report = discover_repos_bounded(
            &cfg,
            DiscoveryBudget::default(),
            &AtomicBool::new(false),
            |batch| {
                found.extend(batch);
                true
            },
        );

        assert_eq!(found, vec![repo.to_string_lossy().into_owned()]);
        assert_eq!(report.repositories, 1);
        assert_eq!(report.visited_entries, 25, "{report:?}");
    }

    #[test]
    fn discovery_nested_roots_match_by_component() {
        let roots = [
            PathBuf::from("/x/a"),
            PathBuf::from("/x/a/sub"),
            PathBuf::from("/x/ab"),
            PathBuf::from("/y"),
        ];
        assert_eq!(
            nested_roots(&roots),
            std::collections::HashSet::from([PathBuf::from("/x/a/sub")])
        );
        assert!(nested_roots(&[PathBuf::from("/x/a"), PathBuf::from("/x/a")]).is_empty());
    }

    #[test]
    fn discovery_cancel_from_emit_stops_before_the_next_batch() {
        // Positive control: callback cancellation already works without nested roots.
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("root");
        for index in 0..5 {
            std::fs::create_dir_all(root.join(format!("r{index}/.git"))).unwrap();
        }
        let cfg = Config {
            repo_roots: vec![root.to_string_lossy().into_owned()],
            repo_scan_depth: 4,
            ..Config::default()
        };
        let cancel = AtomicBool::new(false);
        let mut batches = Vec::new();
        let report = discover_repos_bounded(
            &cfg,
            DiscoveryBudget {
                batch_size: 1,
                ..DiscoveryBudget::default()
            },
            &cancel,
            |batch| {
                batches.push(batch);
                cancel.store(true, Ordering::Relaxed);
                true
            },
        );

        assert!(report.cancelled);
        assert_eq!(batches.len(), 1);
        assert_eq!(report.repositories, 1);
    }

    #[test]
    fn discovery_counts_a_repo_under_nested_roots_once() {
        let base = tempfile::tempdir().unwrap();
        let a = base.path().join("a");
        let sub = a.join("sub");
        let repo = sub.join("r");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let cfg = Config {
            repo_roots: vec![
                a.to_string_lossy().into_owned(),
                sub.to_string_lossy().into_owned(),
            ],
            repo_scan_depth: 4,
            ..Config::default()
        };
        let mut found = Vec::new();
        let report = discover_repos_bounded(
            &cfg,
            DiscoveryBudget::default(),
            &AtomicBool::new(false),
            |batch| {
                found.extend(batch);
                true
            },
        );

        assert_eq!(found, vec![repo.to_string_lossy().into_owned()]);
        assert_eq!(report.repositories, 1);
    }

    #[test]
    fn discovery_keeps_distinct_repos_with_one_basename() {
        // Positive control: equal basenames with different filesystem identities stay distinct.
        let base = tempfile::tempdir().unwrap();
        let first = base.path().join("x/r");
        let second = base.path().join("y/r");
        std::fs::create_dir_all(first.join(".git")).unwrap();
        std::fs::create_dir_all(second.join(".git")).unwrap();
        let cfg = Config {
            repo_roots: vec![base.path().to_string_lossy().into_owned()],
            repo_scan_depth: 4,
            ..Config::default()
        };
        let mut found = Vec::new();
        let report = discover_repos_bounded(
            &cfg,
            DiscoveryBudget::default(),
            &AtomicBool::new(false),
            |batch| {
                found.extend(batch);
                true
            },
        );
        found.sort();

        let mut expected = vec![
            first.to_string_lossy().into_owned(),
            second.to_string_lossy().into_owned(),
        ];
        expected.sort();
        assert_eq!(found, expected);
        assert_eq!(report.repositories, 2);
    }
}
