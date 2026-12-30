//! The service side of the catalog rows behind the TUI's own actions
//! (native-client lane K): `git.sync`, `git.diff`, `bindings.*`,
//! `workspaces.*`, `worktrees.remove`/`rename`, `sidebar.reorder`,
//! `pool.target_adjust` and `notify.mark_*`.
//!
//! Every method here wraps a function the terminal UI already runs for the same
//! action (named on each), so the TUI, a graphical client and the CLI cannot
//! drift: the TUI's copy is being migrated onto these verbs, never the other way
//! round. What lives here is only what the UI's copy cannot give a service: no
//! session, model or loop state, a registry check on every path a caller names
//! (`confine_worktree`), validation of the caller's strings before they reach
//! git, and a typed [`ControlError`] instead of a status line.
//!
//! **Threading.** Git, the filesystem and the DB all run on `spawn_blocking`
//! (the DB under `with_db`, never across a git subprocess). A blocking task
//! cannot be cancelled, so a bounded wait (`GIT_SYNC_DEADLINE`,
//! `REMOVE_DEADLINE`) turns a stuck remote into `Unavailable` for the caller
//! while the child process stays owned and reaped by the git runner.

use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use thegn_core::forge::model::{DiffFile, DiffLineKind, parse_unified_diff};
use thegn_core::models::{FolderRow, WorktreeRow};
use thegn_core::store::{NotificationStore, WorkspaceStore, WorktreeAuxStore};
use thegn_svc::control::{
    AccountBindings, AccountChoice, AccountVerification, AccountVerificationStatus, BindingKind,
    BindingSetReq, BindingsQuery, BindingsReply, ControlApi, ControlError, ControlResult,
    GitDiffAgainst, GitDiffFile, GitDiffFileBody, GitDiffHunk, GitDiffLine, GitDiffLineKind,
    GitDiffQuery, GitDiffReply, GitSyncOp, GitSyncReply, GitSyncReq, NamedBindings,
    NotifyMarkAllReadReq, NotifyMarkReadReq, PoolTargetReply, PoolTargetReq, ReorderDirection,
    SidebarReorderReq, WorkspaceAddReq, WorkspaceInfo, WorkspaceRemoveReply, WorkspaceRemoveReq,
    WorktreeInfo, WorktreeRemoveReply, WorktreeRemoveReq, WorktreeRenameReq,
};

use super::service::DaemonService;

/// How long `git.sync` waits for a push, pull or fetch before answering
/// `Unavailable`. The git runner bounds the child itself; this bounds the
/// caller's wait.
const GIT_SYNC_DEADLINE: Duration = Duration::from_secs(15 * 60);
/// How long `worktrees.remove` waits for destroy hooks, container teardown and
/// `git worktree remove`.
const REMOVE_DEADLINE: Duration = Duration::from_secs(10 * 60);
/// How long a delete from disk waits for the worktree's sessions to end before
/// it refuses (or, with `force`, goes ahead).
// mechanism: outlasts a session's own bounded teardown (process grace, then the recording drain)
const SESSION_END_DEADLINE: Duration = Duration::from_secs(10);
// mechanism: how often that wait re-reads the in-memory session table
const SESSION_END_POLL: Duration = Duration::from_millis(25);
/// Most files a `git.diff` listing page carries, whatever `limit` asks for.
const DIFF_FILE_PAGE: usize = 500;
/// Most hunks one `git.diff` file page carries.
const DIFF_HUNK_PAGE: usize = 200;
/// Bytes of diff line text one `git.diff` file page carries (about half the
/// control wire's 1 MiB frame cap, which leaves room for JSON framing and
/// escaping).
const DIFF_BODY_BUDGET: usize = 512 * 1024;
/// Longest branch name `worktrees.rename` accepts.
const BRANCH_NAME_MAX: usize = 200;

static GIT_MUTATIONS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// One in-flight git mutation for a worktree. The blocking work owns this
/// guard, so cancelling or timing out its request cannot release the claim
/// while a git child is still running.
pub(crate) struct GitMutationGuard(String);

impl Drop for GitMutationGuard {
    fn drop(&mut self) {
        GIT_MUTATIONS
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.0);
    }
}

pub(crate) fn reserve_git_mutation(worktree: &str) -> ControlResult<GitMutationGuard> {
    let mut active = GIT_MUTATIONS.lock().unwrap_or_else(|p| p.into_inner());
    if !active.insert(worktree.to_owned()) {
        return Err(ControlError::FailedPrecondition(
            "another git mutation is already running for this worktree".into(),
        ));
    }
    Ok(GitMutationGuard(worktree.to_owned()))
}

/// Run a mutation with its reservation owned by the non-cancellable blocking
/// task. Dropping the JoinHandle (for example when an HTTP caller disconnects)
/// does not drop the closure or its guard.
pub(crate) fn spawn_git_mutation<F, T>(
    reservation: Option<GitMutationGuard>,
    work: F,
) -> tokio::task::JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let _reservation = reservation;
        work()
    })
}

// --- pure helpers ----------------------------------------------------------

fn join_error(what: &str, error: tokio::task::JoinError) -> ControlError {
    ControlError::Internal(anyhow::anyhow!("{what}: task join: {error}"))
}

/// A caller-supplied path that must be an absolute filesystem path.
pub(crate) fn require_absolute(path: &str, verb: &str) -> ControlResult<()> {
    if path.trim().is_empty() {
        return Err(ControlError::InvalidArgument(format!(
            "{verb} requires a path"
        )));
    }
    if !Path::new(path).is_absolute() {
        return Err(ControlError::InvalidArgument(format!(
            "{verb}: path must be absolute"
        )));
    }
    Ok(())
}

/// A ref name that is safe to hand to git as a positional argument: non-empty,
/// no leading `-` (an option), no control characters.
fn check_ref(name: &str, what: &str) -> ControlResult<()> {
    if name.trim().is_empty() || name.starts_with('-') || name.chars().any(char::is_control) {
        return Err(ControlError::InvalidArgument(format!(
            "{what} is not a usable ref name"
        )));
    }
    Ok(())
}

/// A path relative to a worktree, safe as a git pathspec after `--`: no `..`
/// component, not absolute, no control characters.
fn check_rel_path(path: &str) -> ControlResult<()> {
    let p = Path::new(path);
    let escapes = p
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir));
    if path.is_empty() || p.is_absolute() || escapes || path.chars().any(char::is_control) {
        return Err(ControlError::InvalidArgument(
            "git.diff path must be a relative path inside the worktree".into(),
        ));
    }
    Ok(())
}

fn diff_kind(kind: DiffLineKind) -> GitDiffLineKind {
    match kind {
        DiffLineKind::Context => GitDiffLineKind::Context,
        DiffLineKind::Add => GitDiffLineKind::Add,
        DiffLineKind::Del => GitDiffLineKind::Del,
    }
}

/// One page of the changed-file listing.
fn list_page(files: &[DiffFile], offset: usize, limit: usize) -> (Vec<GitDiffFile>, Option<usize>) {
    let end = offset.saturating_add(limit).min(files.len());
    let page = files
        .get(offset..end)
        .unwrap_or_default()
        .iter()
        .map(|file| {
            let (mut additions, mut deletions) = (0u32, 0u32);
            for line in file.hunks.iter().flat_map(|hunk| &hunk.lines) {
                match line.kind {
                    DiffLineKind::Add => additions = additions.saturating_add(1),
                    DiffLineKind::Del => deletions = deletions.saturating_add(1),
                    DiffLineKind::Context => {}
                }
            }
            GitDiffFile {
                path: file.path.clone(),
                old_path: file.old_path.clone().filter(|old| old != &file.path),
                is_submodule: file.is_submodule,
                additions,
                deletions,
                hunks: u32::try_from(file.hunks.len()).unwrap_or(u32::MAX),
                blob: String::new(),
            }
        })
        .collect();
    (page, (end < files.len()).then_some(end))
}

/// One page of a file's hunks: at most `limit` hunks and `budget` bytes of line
/// text. A page always carries at least one hunk; a single hunk larger than the
/// budget is cut and marked `truncated` rather than refused, so a huge
/// generated file still shows something and the client can see it was cut.
fn hunk_page(file: &DiffFile, offset: usize, limit: usize, budget: usize) -> GitDiffFileBody {
    let mut hunks = Vec::new();
    let mut used = 0usize;
    let mut next = offset;
    for hunk in file.hunks.iter().skip(offset).take(limit) {
        let cost: usize = hunk.lines.iter().map(|l| l.text.len() + 16).sum();
        if !hunks.is_empty() && used + cost > budget {
            break;
        }
        let mut lines = Vec::with_capacity(hunk.lines.len());
        let mut truncated = false;
        let mut hunk_used = 0usize;
        for line in &hunk.lines {
            let line_cost = line.text.len() + 16;
            if used + hunk_used + line_cost > budget && !lines.is_empty() {
                truncated = true;
                break;
            }
            hunk_used += line_cost;
            lines.push(GitDiffLine {
                kind: diff_kind(line.kind),
                text: line.text.clone(),
                old_lineno: line.old_lineno,
                new_lineno: line.new_lineno,
            });
        }
        used += hunk_used;
        hunks.push(GitDiffHunk {
            header: hunk.header.clone(),
            lines,
            truncated,
        });
        next += 1;
    }
    GitDiffFileBody {
        blob: String::new(),
        path: file.path.clone(),
        total_hunks: file.hunks.len(),
        hunks,
        next_offset: (next < file.hunks.len()).then_some(next),
    }
}

/// Map a finished `git.sync` op to a reply or a typed refusal.
fn sync_outcome(op: GitSyncOp, result: crate::gitmut::GitOpResult) -> ControlResult<GitSyncReply> {
    use crate::gitmut::GitOpResult;
    match result {
        GitOpResult::Ok(note) => Ok(GitSyncReply { op, note }),
        GitOpResult::Err(message) => Err(ControlError::FailedPrecondition(message)),
        GitOpResult::NoUpstream { remote, branch } => Err(ControlError::FailedPrecondition(
            format!("{branch} has no upstream on {remote}; run `git push -u {remote} {branch}`"),
        )),
        GitOpResult::Stopped(_) => Err(ControlError::Conflict(
            "the operation stopped on a conflict; resolve it in the worktree".into(),
        )),
        other => Err(ControlError::Internal(anyhow::anyhow!(
            "git.sync: unexpected result {other:?}"
        ))),
    }
}

/// The error of a failed `worktrees.create` plan whose cause is the caller's
/// `base` (an unknown or unsafe ref), kept apart from an internal failure.
#[derive(Debug)]
pub(crate) struct BaseRefError(pub String);

impl std::fmt::Display for BaseRefError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BaseRefError {}

/// Check that `base` names an existing commit of the repository at `root`,
/// returning it as git should receive it. Used by `worktrees.create`.
pub(crate) fn verified_base(root: &Path, base: &str) -> anyhow::Result<String> {
    if let Err(ControlError::InvalidArgument(message)) = check_ref(base, "base") {
        return Err(anyhow::Error::new(BaseRefError(message)));
    }
    let spec = format!("{base}^{{commit}}");
    match thegn_core::util::git_out_result(root, &["rev-parse", "--verify", "--quiet", &spec]) {
        Ok(_) => Ok(base.to_owned()),
        Err(_) => Err(anyhow::Error::new(BaseRefError(format!(
            "base '{base}' is not a commit of this repository"
        )))),
    }
}

/// Map the error of the `worktrees.create` plan phase: a [`BaseRefError`] is the
/// caller's mistake, anything else an internal failure.
pub(crate) fn map_create_plan_error(error: anyhow::Error) -> ControlError {
    match error.downcast_ref::<BaseRefError>() {
        Some(base) => ControlError::InvalidArgument(base.0.clone()),
        None => ControlError::Internal(error),
    }
}

/// The base a `worktrees.create` request names: its own `base`, else its
/// template's. An unknown template is the caller's mistake.
pub(crate) fn requested_base(
    cfg: &thegn_core::config::Config,
    base: Option<&str>,
    template: Option<&str>,
) -> ControlResult<Option<String>> {
    let from_template = match template.filter(|t| !t.is_empty()) {
        Some(name) => cfg
            .worktree_templates
            .iter()
            .find(|t| t.name == name)
            .ok_or_else(|| ControlError::NotFound(format!("no worktree template named {name}")))?
            .base
            .clone()
            .filter(|b| !b.is_empty()),
        None => None,
    };
    Ok(base
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(str::to_owned)
        .or(from_template))
}

/// Failure of [`plan_worktree_order`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum OrderRefusal {
    /// The moved worktree is not in the repository's list.
    UnknownWorktree(String),
    /// `before` names no worktree of the target run.
    BeforeNotInRun(String),
    /// The home checkout is anchored at the head of the loose run.
    Home,
}

impl From<OrderRefusal> for ControlError {
    fn from(refusal: OrderRefusal) -> Self {
        match refusal {
            OrderRefusal::UnknownWorktree(path) => {
                ControlError::NotFound(format!("worktree not registered with thegn: {path}"))
            }
            OrderRefusal::BeforeNotInRun(path) => ControlError::InvalidArgument(format!(
                "sidebar.reorder: {path} is not in the target folder or loose list"
            )),
            OrderRefusal::Home => ControlError::InvalidArgument(
                "sidebar.reorder: the home worktree is anchored at the top of its project".into(),
            ),
        }
    }
}

/// The repository's new worktree order after moving `moved` into the run
/// `target_folder` (`None` = the loose list), before `before` or at the end of
/// the run. `order` is the repository's worktrees in their current order, each
/// with its folder id. Pure: the same shape as the plan the TUI's
/// `sidebar_order::step` computes and persists (`position = index`).
pub(crate) fn plan_worktree_order(
    order: &[(String, Option<i64>)],
    home: &str,
    moved: &str,
    before: Option<&str>,
    target_folder: Option<i64>,
) -> Result<Vec<String>, OrderRefusal> {
    if moved == home {
        return Err(OrderRefusal::Home);
    }
    if !order.iter().any(|(path, _)| path == moved) {
        return Err(OrderRefusal::UnknownWorktree(moved.to_owned()));
    }
    let mut rest: Vec<(String, Option<i64>)> = order
        .iter()
        .filter(|(path, _)| path != moved)
        .cloned()
        .collect();
    let at = match before {
        Some(anchor) => {
            if target_folder.is_none() && anchor == home {
                return Err(OrderRefusal::Home);
            }
            rest.iter()
                .position(|(path, folder)| path == anchor && *folder == target_folder)
                .ok_or_else(|| OrderRefusal::BeforeNotInRun(anchor.to_owned()))?
        }
        None => rest
            .iter()
            .rposition(|(_, folder)| *folder == target_folder)
            .map_or(rest.len(), |last| last + 1),
    };
    rest.insert(at, (moved.to_owned(), target_folder));
    Ok(rest.into_iter().map(|(path, _)| path).collect())
}

/// `items` with `moved` taken out and put before `before` (or last). `None` when
/// `moved` is absent or `before` names nothing in the list.
fn plan_simple_order<T: Clone + PartialEq>(
    items: &[T],
    moved: &T,
    before: Option<&T>,
) -> Option<Vec<T>> {
    if !items.contains(moved) {
        return None;
    }
    let mut rest: Vec<T> = items.iter().filter(|i| *i != moved).cloned().collect();
    let at = match before {
        Some(anchor) => rest.iter().position(|i| i == anchor)?,
        None => rest.len(),
    };
    rest.insert(at, moved.clone());
    Some(rest)
}

/// The result of `pool.target_adjust`'s host function, classified. The host
/// function reports in status-line prose (`handlers::provision::adjust_pool_target`);
/// its success line is `warm pool target: N spare(s)`, which a test pins against
/// the real function so a rewording is caught here, not in production.
fn classify_pool_message(message: &str) -> ControlResult<u32> {
    if let Some(n) = message
        .strip_prefix("warm pool target: ")
        .and_then(|rest| rest.strip_suffix(" spare(s)"))
        .and_then(|n| n.parse::<u32>().ok())
    {
        return Ok(n);
    }
    if message.contains("persist failed") || message.contains("cannot read the current target") {
        return Err(ControlError::Internal(anyhow::anyhow!("{message}")));
    }
    Err(ControlError::FailedPrecondition(message.to_owned()))
}

fn workspace_info(row: thegn_core::models::WorkspaceRow) -> WorkspaceInfo {
    WorkspaceInfo {
        repo_path: row.repo_path,
        name: row.name,
        kind: row.kind,
        created_at: row.created_at,
        last_active: row.last_active,
    }
}

/// The registry row for `path`: an exact match, else a match after
/// canonicalizing the paths of local rows (a trailing slash or a symlink alias).
/// A remote row's path is opaque and never touches the host filesystem.
fn find_worktree<'a>(rows: &'a [WorktreeRow], path: &str) -> Option<&'a WorktreeRow> {
    if let Some(row) = rows.iter().find(|row| row.worktree == path) {
        return Some(row);
    }
    let canonical = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p));
    let want = canonical(path);
    rows.iter().find(|row| {
        let location = row.location.trim();
        (location.is_empty() || location == "local") && canonical(&row.worktree) == want
    })
}

fn is_home(row: &WorktreeRow) -> bool {
    !row.repo_root.is_empty() && row.worktree == row.repo_root
}

fn folder_named<'a>(folders: &'a [FolderRow], name: &str) -> Option<&'a FolderRow> {
    folders.iter().find(|f| f.name == name)
}

// --- the DB-backed halves ---------------------------------------------------

fn bindings_reply(
    cfg: &thegn_core::config::Config,
    db: &thegn_core::db::Db,
    worktree: &str,
) -> anyhow::Result<BindingsReply> {
    let slug = crate::run::bundle_scope_slug(db, worktree)?;
    let repo_root = db
        .worktrees()?
        .into_iter()
        .find(|row| row.worktree == worktree)
        .map(|row| row.repo_root)
        .ok_or_else(|| anyhow::anyhow!("worktree disappeared during bindings read"))?;
    let accounts = thegn_core::account::providers()
        .iter()
        .map(|provider| AccountBindings {
            provider: provider.id.to_owned(),
            active: thegn_core::account::active_name(
                cfg,
                db,
                worktree,
                slug.as_deref(),
                provider.id,
            ),
            accounts: thegn_core::account::list(cfg, db, provider.id)
                .into_iter()
                .map(|a| AccountChoice {
                    name: a.name,
                    authed: a.authed,
                })
                .collect(),
        })
        .collect();
    Ok(BindingsReply {
        worktree: worktree.to_owned(),
        accounts,
        bundles: NamedBindings {
            active: thegn_core::bundle::active_name(cfg, db, worktree, slug.as_deref()),
            names: cfg.bundle.keys().cloned().collect(),
        },
        identities: NamedBindings {
            active: thegn_core::identity::active_name(db, worktree, slug.as_deref()),
            names: cfg.identities.keys().cloned().collect(),
        },
        verification: None,
        connections: super::native_connections::rows(&super::native_connections::entries(
            cfg, db, worktree, &repo_root,
        )?),
    })
}

/// Validate and apply one `bindings.set`; the reply is the fresh listing.
fn apply_binding(
    cfg: &thegn_core::config::Config,
    db: &thegn_core::db::Db,
    req: &BindingSetReq,
) -> ControlResult<BindingsReply> {
    use crate::run::run_pending_db::{
        set_account_binding, set_bundle_binding, set_identity_binding,
    };
    let invalid = |m: String| ControlError::InvalidArgument(m);
    let name = req.name.as_deref().map(str::trim).filter(|n| !n.is_empty());
    match req.kind {
        BindingKind::Account => {
            let provider = req.provider.as_deref().ok_or_else(|| {
                invalid("bindings.set: an account binding needs a provider".into())
            })?;
            let name = name.ok_or_else(|| {
                invalid("bindings.set: an account binding cannot be cleared; pick another".into())
            })?;
            if thegn_core::account::provider(provider).is_none() {
                return Err(invalid(format!(
                    "bindings.set: unknown provider {provider}"
                )));
            }
            if !thegn_core::account::list(cfg, db, provider)
                .iter()
                .any(|a| a.name == name)
            {
                return Err(ControlError::NotFound(format!(
                    "bindings.set: no {provider} account named {name}"
                )));
            }
            set_account_binding(db, &req.worktree, provider, name)?;
        }
        BindingKind::Bundle | BindingKind::Identity => {
            if req.provider.is_some() {
                return Err(invalid(
                    "bindings.set: only an account binding takes a provider".into(),
                ));
            }
            let known = |names: Vec<&String>| names.into_iter().any(|n| Some(n.as_str()) == name);
            if req.kind == BindingKind::Bundle {
                if name.is_some() && !known(cfg.bundle.keys().collect()) {
                    return Err(ControlError::NotFound(format!(
                        "bindings.set: no bundle named {}",
                        name.unwrap_or_default()
                    )));
                }
                set_bundle_binding(db, &req.worktree, name)?;
            } else {
                if name.is_some() && !known(cfg.identities.keys().collect()) {
                    return Err(ControlError::NotFound(format!(
                        "bindings.set: no identity named {}",
                        name.unwrap_or_default()
                    )));
                }
                set_identity_binding(db, &req.worktree, name)?;
            }
        }
    }
    bindings_reply(cfg, db, &req.worktree).map_err(ControlError::Internal)
}

impl DaemonService {
    /// `git.sync`: `gitmut::execute_for_worktree` with the op the git panel's
    /// fast path enqueues (`enqueue_git_op`), so a push here and a push from the
    /// TUI are the same code.
    pub(crate) async fn native_git_sync(&self, req: GitSyncReq) -> ControlResult<GitSyncReply> {
        require_absolute(&req.worktree, "git.sync")?;
        let _reservation = reserve_git_mutation(&req.worktree)?;
        self.confine_worktree(&req.worktree).await?;
        let op = match req.op {
            GitSyncOp::Push => crate::gitmut::GitOp::Push {
                force: thegn_svc::git::ForceMode::None,
            },
            GitSyncOp::Pull => crate::gitmut::GitOp::Pull,
            GitSyncOp::Fetch => crate::gitmut::GitOp::Fetch,
        };
        let override_gpg = self.config.git.override_gpg;
        let worktree = PathBuf::from(&req.worktree);
        let task = spawn_git_mutation(Some(_reservation), move || {
            crate::gitmut::execute_for_worktree(op, &worktree, override_gpg)
        });
        let finished = tokio::time::timeout(GIT_SYNC_DEADLINE, task).await;
        // The panel's git section changed whether or not the op succeeded
        // (a failed pull can leave a conflict).
        self.views
            .poke(&thegn_core::view::TopicId::Panel(req.worktree.clone()));
        let result = finished
            .map_err(|_| {
                ControlError::Unavailable(format!(
                    "git {} is still running; check the worktree before retrying",
                    op_label(req.op)
                ))
            })?
            .map_err(|e| join_error("git.sync", e))?;
        sync_outcome(req.op, result)
    }

    /// `git.diff`: the diff the TUI's diff view builds (`actions::spawn_diff_view_fetch`:
    /// default branch, merge-base, `git diff`, `parse_unified_diff`), paged.
    pub(crate) async fn native_git_diff(&self, query: GitDiffQuery) -> ControlResult<GitDiffReply> {
        require_absolute(&query.worktree, "git.diff")?;
        if let Some(base) = &query.base {
            check_ref(base, "base")?;
        }
        if let Some(path) = &query.path {
            check_rel_path(path)?;
        }
        self.confine_worktree(&query.worktree).await?;
        tokio::task::spawn_blocking(move || diff_blocking(query))
            .await
            .map_err(|e| join_error("git.diff", e))?
    }

    /// `bindings.list`: the rows of the TUI's account, bundle and identity
    /// pickers (`palette::build_*_palette`), as data.
    pub(crate) async fn native_bindings_list(
        &self,
        query: BindingsQuery,
    ) -> ControlResult<BindingsReply> {
        require_absolute(&query.worktree, "bindings.list")?;
        self.confine_worktree(&query.worktree).await?;
        let (provider, account) = match (query.provider, query.account) {
            (None, None) => (None, None),
            (Some(provider), Some(account)) => (Some(provider), Some(account)),
            _ => {
                return Err(ControlError::InvalidArgument(
                    "bindings.list verification requires both provider and account".into(),
                ));
            }
        };
        let cfg = self.config.clone();
        let worktree = query.worktree;
        let (mut reply, repo_root) = self
            .with_db(move |db| {
                let repo_root = db
                    .worktrees()?
                    .into_iter()
                    .find(|row| row.worktree == worktree)
                    .map(|row| row.repo_root)
                    .ok_or_else(|| anyhow::anyhow!("worktree disappeared during bindings read"))?;
                let reply = bindings_reply(&cfg, db, &worktree)?;
                Ok((reply, repo_root))
            })
            .await?;
        if let (Some(provider), Some(account)) = (provider, account) {
            let root = PathBuf::from(&repo_root);
            let issues = self.config.repo_issues(Some(&root));
            let router = thegn_svc::issue::IssueRouter::from_config_at(&issues, Some(&root));
            let result = router.verify_account(&provider, &account).await;
            let status = match result {
                Ok(()) => AccountVerificationStatus::Healthy,
                Err(thegn_svc::issue::IssueError::Auth(_)) => {
                    AccountVerificationStatus::AuthenticationFailed
                }
                Err(thegn_svc::issue::IssueError::PermissionDenied(_)) => {
                    AccountVerificationStatus::PermissionDenied
                }
                Err(
                    thegn_svc::issue::IssueError::Network(_)
                    | thegn_svc::issue::IssueError::Timeout(_),
                ) => AccountVerificationStatus::NetworkFailure,
                Err(_) => AccountVerificationStatus::Unknown,
            };
            let checked_at_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .min(i64::MAX as u128) as i64;
            reply.verification = Some(AccountVerification {
                provider: provider.clone(),
                account: account.clone(),
                client: provider,
                checked_at_ms,
                status,
            });
        }
        Ok(reply)
    }

    /// `bindings.set`: `run_pending_db::{set_account,set_bundle,set_identity}_binding`,
    /// the writes behind the TUI's pickers.
    pub(crate) async fn native_bindings_set(
        &self,
        req: BindingSetReq,
    ) -> ControlResult<BindingsReply> {
        require_absolute(&req.worktree, "bindings.set")?;
        self.confine_worktree(&req.worktree).await?;
        let cfg = self.config.clone();
        self.with_db(move |db| Ok(apply_binding(&cfg, db, &req)))
            .await?
    }

    /// `workspaces.list`: the rows of the project switcher
    /// (`palette::build_workspace_switch_palette` reads `db.workspaces()`).
    pub(crate) async fn native_workspaces_list(&self) -> ControlResult<Vec<WorkspaceInfo>> {
        self.with_db(|db| Ok(db.workspaces()?.into_iter().map(workspace_info).collect()))
            .await
    }

    /// `workspaces.add`: `workspace_create::resolve_workspace_input` and the DB
    /// writes of `seed_workspace_create`, without the session preparation that
    /// only the TUI's switch needs. A URL is refused: cloning is a separate,
    /// long operation.
    pub(crate) async fn native_workspace_add(
        &self,
        req: WorkspaceAddReq,
    ) -> ControlResult<WorkspaceInfo> {
        let input = req.path.trim().to_owned();
        if input.is_empty() {
            return Err(ControlError::InvalidArgument(
                "workspaces.add requires a path".into(),
            ));
        }
        if input.contains("://") || input.starts_with("git@") {
            return Err(ControlError::InvalidArgument(
                "workspaces.add takes a directory on the service host; clone the repository first"
                    .into(),
            ));
        }
        let expanded = thegn_core::util::expand_tilde(&input);
        if !Path::new(&expanded).is_absolute() {
            return Err(ControlError::InvalidArgument(
                "workspaces.add: path must be absolute".into(),
            ));
        }
        let cfg = self.config.clone();
        let resolved = tokio::task::spawn_blocking(move || {
            crate::workspace_create::resolve_workspace_input(&input, &cfg)
        })
        .await
        .map_err(|e| join_error("workspaces.add", e))?
        .map_err(|e| ControlError::InvalidArgument(format!("{e:#}")))?;
        let (root, name) = match resolved {
            crate::workspace_create::WorkspaceResolution::Repo { root, name } => (root, name),
            crate::workspace_create::WorkspaceResolution::NotARepo(path) => {
                return Err(ControlError::FailedPrecondition(format!(
                    "{} is not a git repository",
                    path.display()
                )));
            }
        };
        let root_s = root.to_string_lossy().into_owned();
        let info = self
            .with_db(move |db| {
                db.put_workspace(&root_s, &name, "repo")?;
                db.touch_repo(&root_s, &name)?;
                // An explicit add is intent to keep the workspace: lift a prior
                // removal's tombstone, as the TUI's switch does.
                db.clear_workspace_tombstone(&root_s)?;
                thegn_core::repo::repo_slug_with_checked(db, Path::new(&root_s))?;
                db.workspaces()?
                    .into_iter()
                    .find(|w| w.repo_path == root_s)
                    .map(workspace_info)
                    .ok_or_else(|| anyhow::anyhow!("workspace {root_s} vanished after the add"))
            })
            .await?;
        self.views.roster_changed();
        Ok(info)
    }

    /// `workspaces.remove`: `workspace_remove::forget_workspace_in_db`, the
    /// keep-files path of the TUI's remove (its disk-deleting path is
    /// `spawn_workspace_destroy`, which reports to the UI loop and has no
    /// service equivalent yet).
    pub(crate) async fn native_workspace_remove(
        &self,
        req: WorkspaceRemoveReq,
    ) -> ControlResult<WorkspaceRemoveReply> {
        require_absolute(&req.repo, "workspaces.remove")?;
        let repo = req.repo.clone();
        let (paths, orphans) = self
            .with_db(move |db| {
                let known = db.workspaces()?.into_iter().any(|w| w.repo_path == repo);
                if !known {
                    return Ok(None);
                }
                let slug = db
                    .repo_slug_lookup(&repo)?
                    .unwrap_or_else(|| thegn_core::repo::repo_slug(Path::new(&repo)));
                let mut paths: Vec<String> = db
                    .worktrees()?
                    .into_iter()
                    .filter(|w| w.repo_root == repo)
                    .map(|w| w.worktree)
                    .collect();
                paths.push(repo.clone());
                let orphans = crate::handlers::workspace_remove::forget_workspace_in_db(
                    db, &repo, &repo, &slug,
                );
                Ok(Some((paths, orphans)))
            })
            .await?
            .ok_or_else(|| ControlError::NotFound(format!("no workspace {}", req.repo)))?;
        // End what ran in the workspace: the sessions other tab layouts held for
        // it (orphans) and every live session opened for one of its worktrees.
        let mut doomed: std::collections::BTreeSet<String> = orphans.into_iter().collect();
        for info in self.list_sessions().await? {
            if info.exited_at_ms.is_none()
                && info
                    .worktree
                    .as_deref()
                    .is_some_and(|w| paths.iter().any(|p| p == w))
            {
                doomed.insert(info.id);
            }
        }
        let mut killed = 0usize;
        for id in doomed {
            match self.kill(&id).await {
                Ok(()) => killed += 1,
                Err(ControlError::NotFound(_)) => {}
                Err(error) => {
                    tracing::warn!(target: "thegn::control", session = %id, %error, "workspaces.remove could not end a session");
                }
            }
        }
        self.views.roster_changed();
        Ok(WorkspaceRemoveReply {
            repo: req.repo,
            sessions_killed: killed,
        })
    }

    /// `worktrees.remove`: close (`worktree_delete::close_groups_durably`) or
    /// delete from disk (`cmd::wt::rm_for_control`, the transaction `wt rm`
    /// runs). Never the home checkout; deleting a dirty checkout needs `force`.
    /// A delete ends the worktree's sessions before it touches the files.
    pub(crate) async fn native_worktree_remove(
        &self,
        req: WorktreeRemoveReq,
    ) -> ControlResult<WorktreeRemoveReply> {
        require_absolute(&req.worktree, "worktrees.remove")?;
        let row = self.registered_worktree(&req.worktree).await?;
        if is_home(&row) {
            return Err(ControlError::InvalidArgument(
                "the home worktree can't be closed or deleted".into(),
            ));
        }
        if req.delete_files {
            self.delete_worktree_files(&row, &req).await?;
        } else {
            let cfg = self.config.clone();
            let outcome = self
                .with_db(move |db| {
                    let group = crate::session::WorktreeGroup::new(
                        row.tab_name.clone(),
                        crate::session::GroupKind::Branch,
                        row.worktree.clone(),
                    );
                    Ok(crate::handlers::worktree_delete::close_groups_durably(
                        db,
                        &row.repo_root,
                        &[group],
                        Some(&cfg),
                    ))
                })
                .await?;
            if let Some(notice) =
                crate::handlers::worktree_delete::close_failure_notice(&outcome.failures)
            {
                return Err(ControlError::FailedPrecondition(notice));
            }
            // Provider sandboxes the close left running. `WorktreeRemoveReply`
            // has no field for them (it is wire-visible), so say so in the log
            // the way the UI path says so in its status line.
            if let Some(notice) =
                crate::handlers::worktree_delete::kept_sandbox_notice(&outcome.kept)
            {
                tracing::warn!(target: "thegn::worktree", worktree = %req.worktree, "{notice}");
            }
            self.end_worktree_sessions(&req.worktree).await;
        }
        self.views.roster_changed();
        Ok(WorktreeRemoveReply {
            worktree: req.worktree,
            deleted_files: req.delete_files,
        })
    }

    async fn delete_worktree_files(
        &self,
        row: &WorktreeRow,
        req: &WorktreeRemoveReq,
    ) -> ControlResult<()> {
        let force = req.force;
        if !force {
            let path = PathBuf::from(&row.worktree);
            let dirty = tokio::task::spawn_blocking(move || {
                let loc = thegn_core::remote::GitLoc::for_worktree_op(&path, "worktrees.remove")?;
                use thegn_svc::git::GitBackend;
                thegn_svc::git::CliGit
                    .status(&loc)
                    .map(|files| !files.is_empty())
                    .map_err(|e| format!("could not read the worktree's status: {e}"))
            })
            .await
            .map_err(|e| join_error("worktrees.remove", e))?
            .map_err(ControlError::FailedPrecondition)?;
            if dirty {
                return Err(ControlError::FailedPrecondition(
                    "the worktree has uncommitted changes; pass force to delete it anyway".into(),
                ));
            }
        }
        let Some(claim) =
            crate::worktree_lifecycle::try_scoped_destroy_path(Path::new(&row.worktree))
        else {
            return Err(ControlError::Conflict(
                "the worktree is already being removed".into(),
            ));
        };
        // Past the checks above: end what runs in the checkout while its files
        // are still there. The registry's spelling and the caller's can differ.
        let spellings = [row.worktree.as_str(), req.worktree.as_str()];
        let still_live = self.drain_worktree_sessions(&spellings).await;
        if !still_live.is_empty() {
            let ids = still_live.join(", ");
            if !force {
                return Err(ControlError::FailedPrecondition(format!(
                    "the worktree was not deleted: these sessions did not end within {} s: {ids}; \
                     retry, or pass force to delete it anyway (force also discards uncommitted changes)",
                    SESSION_END_DEADLINE.as_secs()
                )));
            }
            tracing::warn!(target: "thegn::control", worktree = %row.worktree, sessions = %ids, "worktrees.remove: deleting although sessions did not end");
        }
        let cfg = self.config.clone();
        let path = row.worktree.clone();
        let task = tokio::task::spawn_blocking(move || {
            // The claim lives as long as the removal, even if the caller leaves.
            let _claim = claim;
            crate::cmd::wt::rm_for_control(&cfg, &path, force)
        });
        tokio::time::timeout(REMOVE_DEADLINE, task)
            .await
            .map_err(|_| {
                ControlError::Unavailable(
                    "the removal is still running; check the worktree before retrying".into(),
                )
            })?
            .map_err(|e| join_error("worktrees.remove", e))?
            .map_err(|error| {
                if error.downcast_ref::<crate::cmd::NotFound>().is_some() {
                    ControlError::NotFound(format!("{error:#}"))
                } else {
                    ControlError::FailedPrecondition(format!("{error:#}"))
                }
            })?;
        // A session opened while the hooks ran would be left in a deleted
        // directory. Not after a forced delete: its stragglers were waited for.
        if still_live.is_empty() {
            let late = self.drain_worktree_sessions(&spellings).await;
            if !late.is_empty() {
                tracing::warn!(target: "thegn::control", worktree = %row.worktree, sessions = %late.join(", "), "worktrees.remove: sessions opened during the delete did not end");
            }
        }
        Ok(())
    }

    /// Ids of the sessions opened for any of these spellings of a worktree that
    /// are still in the live table.
    async fn live_worktree_sessions(&self, spellings: &[&str]) -> Vec<String> {
        let mut ids: Vec<String> = self
            .sessions
            .lock()
            .await
            .iter()
            .filter(|(_, entry)| {
                entry
                    .meta
                    .worktree
                    .as_deref()
                    .is_some_and(|worktree| spellings.contains(&worktree))
            })
            .map(|(id, _)| id.clone())
            .collect();
        ids.sort();
        ids
    }

    /// End the worktree's live sessions and wait, at most
    /// [`SESSION_END_DEADLINE`], until they have left the live table. A session
    /// opened meanwhile is ended too. Returns the ids that are still live.
    async fn drain_worktree_sessions(&self, spellings: &[&str]) -> Vec<String> {
        let drain = async {
            let mut asked = HashSet::new();
            loop {
                let live = self.live_worktree_sessions(spellings).await;
                if live.is_empty() {
                    return;
                }
                // Together, so one session with a full mailbox does not keep
                // the others from being asked.
                let fresh: Vec<String> = live
                    .into_iter()
                    .filter(|id| asked.insert(id.clone()))
                    .collect();
                futures::future::join_all(fresh.iter().map(|id| async move {
                    if let Err(error) = self.kill(id).await
                        && !matches!(error, ControlError::NotFound(_))
                    {
                        tracing::warn!(target: "thegn::control", session = %id, %error, "worktrees.remove could not end a session");
                    }
                }))
                .await;
                tokio::time::sleep(SESSION_END_POLL).await;
            }
        };
        match tokio::time::timeout(SESSION_END_DEADLINE, drain).await {
            Ok(()) => Vec::new(),
            Err(_) => self.live_worktree_sessions(spellings).await,
        }
    }

    /// End the live sessions opened for `worktree` (what the TUI does by
    /// reaping the group's panes). Best effort: a session that already ended is
    /// not an error.
    async fn end_worktree_sessions(&self, worktree: &str) {
        let Ok(sessions) = self.list_sessions().await else {
            return;
        };
        for info in sessions {
            if info.exited_at_ms.is_none()
                && info.worktree.as_deref() == Some(worktree)
                && let Err(error) = self.kill(&info.id).await
                && !matches!(error, ControlError::NotFound(_))
            {
                tracing::warn!(target: "thegn::control", session = %info.id, %error, "worktrees.remove could not end a session");
            }
        }
    }

    async fn registered_worktree(&self, path: &str) -> ControlResult<WorktreeRow> {
        let wanted = path.to_owned();
        self.with_db(move |db| Ok(find_worktree(&db.worktrees()?, &wanted).cloned()))
            .await?
            .ok_or_else(|| {
                ControlError::NotFound(format!("worktree not registered with thegn: {path}"))
            })
    }

    /// `worktrees.rename`: `handlers::worktree_rename::rename_checked`, the
    /// blocking body of the TUI's rename, then the registry rewrite its
    /// completion queues (`db.rename_worktree`).
    pub(crate) async fn native_worktree_rename(
        &self,
        req: WorktreeRenameReq,
    ) -> ControlResult<WorktreeInfo> {
        require_absolute(&req.worktree, "worktrees.rename")?;
        let to = req.to.trim().to_owned();
        if to.is_empty() || to.len() > BRANCH_NAME_MAX || to.chars().any(char::is_control) {
            return Err(ControlError::InvalidArgument(
                "worktrees.rename: the new name is empty, too long or has control characters"
                    .into(),
            ));
        }
        check_ref(&to, "the new name")?;
        let wanted = req.worktree.clone();
        let (row, observed) = self
            .with_db(move |db| {
                let row = find_worktree(&db.worktrees()?, &wanted).cloned();
                let observed = row.as_ref().map(|r| db.observe_merge_claim(&r.worktree));
                Ok((row, observed))
            })
            .await?;
        let row = row.ok_or_else(|| {
            ControlError::NotFound(format!(
                "worktree not registered with thegn: {}",
                req.worktree
            ))
        })?;
        if is_home(&row) {
            return Err(ControlError::InvalidArgument(
                "the home worktree can't be renamed".into(),
            ));
        }
        let location = row.location.trim();
        if !(location.is_empty() || location == "local") {
            return Err(ControlError::FailedPrecondition(
                "renaming a remote worktree is not supported".into(),
            ));
        }
        let observed = observed.unwrap_or_else(|| Ok(None));
        let cfg = self.config.clone();
        let (root, old_path) = (PathBuf::from(&row.repo_root), row.worktree.clone());
        let renamed = tokio::task::spawn_blocking(move || {
            // The live branch, as the TUI passes it: the registry's is only what
            // the worktree was created with.
            let old_branch = thegn_core::util::git_out_result(
                Path::new(&old_path),
                &["symbolic-ref", "--quiet", "--short", "HEAD"],
            )
            .map_err(|_| {
                "worktrees.rename: the worktree has a detached HEAD, so there is no branch to rename"
                    .to_owned()
            })?;
            Ok::<_, String>(crate::handlers::worktree_rename::rename_checked(
                &root, &old_path, &old_branch, &to, &cfg, observed,
            ))
        })
        .await
        .map_err(|e| join_error("worktrees.rename", e))?
        .map_err(ControlError::FailedPrecondition)?;
        let (want, result) = renamed;
        let new_path = result.map_err(|reason| {
            if reason.contains("merge-queue") {
                ControlError::Conflict(reason)
            } else {
                ControlError::FailedPrecondition(reason)
            }
        })?;
        let new_path_s = new_path.to_string_lossy().into_owned();
        let slug = crate::sidebar::split_tab(&row.tab_name)
            .map(|(slug, _)| slug)
            .unwrap_or_default();
        let tab = thegn_core::repo::branch_tab(&slug, &want);
        // A same-name rename succeeds with the old path: there is no move to
        // persist, and rename_worktree's cleanup would retire historical
        // merge-queue events for a worktree with no queue row.
        if row.worktree != new_path_s {
            let (old, new, branch) = (row.worktree.clone(), new_path_s.clone(), want.clone());
            self.with_db(move |db| db.rename_worktree(&old, &new, &tab, &branch))
                .await?;
        }
        self.views.roster_changed();
        Ok(WorktreeInfo {
            id: super::views::worktree_id(&new_path_s),
            path: new_path_s,
            branch: want,
            repo_root: row.repo_root,
            location: row.location,
            created_at: row.created_at,
        })
    }

    /// `sidebar.reorder`: `set_worktree_folder` + `set_worktree_order` /
    /// `set_folder_order` / `set_workspace_order`, the writes behind the TUI's
    /// `persist_worktree_order` and `persist_folder_order`, with the new order
    /// computed from the registry rather than the TUI's row list.
    pub(crate) async fn native_sidebar_reorder(&self, req: SidebarReorderReq) -> ControlResult<()> {
        self.with_db(move |db| match req {
            SidebarReorderReq::Worktree {
                worktree,
                before,
                folder,
                direction,
            } => reorder_worktree(
                db,
                &worktree,
                before.as_deref(),
                folder.as_deref(),
                direction,
            ),
            SidebarReorderReq::Folder {
                repo,
                folder,
                before,
                direction,
            } => {
                let folders = db.folders_for_workspace(&repo)?;
                let moved = folder_named(&folders, &folder)
                    .ok_or_else(|| folder_missing(&folder, &repo))?;
                let anchor = match before.as_deref() {
                    Some(name) => Some(
                        folder_named(&folders, name)
                            .ok_or_else(|| folder_missing(name, &repo))?
                            .folder_id,
                    ),
                    None => None,
                };
                let ids: Vec<i64> = folders.iter().map(|f| f.folder_id).collect();
                check_direction(&ids, &moved.folder_id, anchor.as_ref(), direction)?;
                let order = plan_simple_order(&ids, &moved.folder_id, anchor.as_ref()).ok_or_else(
                    || {
                        anyhow::Error::new(ControlError::InvalidArgument(
                            "sidebar.reorder: the folder to land before is not in the list".into(),
                        ))
                    },
                )?;
                db.set_folder_order(&repo, &order)
            }
            SidebarReorderReq::Workspace {
                repo,
                before,
                direction,
            } => {
                let paths: Vec<String> =
                    db.workspaces()?.into_iter().map(|w| w.repo_path).collect();
                if !paths.contains(&repo) {
                    return Err(anyhow::Error::new(ControlError::NotFound(format!(
                        "no workspace {repo}"
                    ))));
                }
                check_direction(&paths, &repo, before.as_ref(), direction)?;
                let order = plan_simple_order(&paths, &repo, before.as_ref()).ok_or_else(|| {
                    anyhow::Error::new(ControlError::InvalidArgument(
                        "sidebar.reorder: the workspace to land before is not registered".into(),
                    ))
                })?;
                db.set_workspace_order(&order)
            }
        })
        .await
        .map_err(typed)?;
        self.views.poke(&thegn_core::view::TopicId::Worktrees);
        self.views.poke(&thegn_core::view::TopicId::Sidebar);
        Ok(())
    }

    /// `pool.target_adjust`: `handlers::provision::adjust_pool_target`, the
    /// writer behind the TUI's `warm-pool-increment`/`-decrement`.
    pub(crate) async fn native_pool_target_adjust(
        &self,
        req: PoolTargetReq,
    ) -> ControlResult<PoolTargetReply> {
        require_absolute(&req.worktree, "pool.target_adjust")?;
        self.confine_worktree(&req.worktree).await?;
        let cfg = self.config.clone();
        let message = self
            .with_db(move |db| {
                Ok(crate::handlers::provision::adjust_pool_target(
                    db,
                    &cfg,
                    &req.worktree,
                    req.delta,
                ))
            })
            .await?;
        classify_pool_message(&message).map(|target| PoolTargetReply { target })
    }

    /// `notify.mark_read`: `NotificationStore::mark_notification_read`. Marking
    /// an id that no longer exists is a no-op, as in the TUI's inbox.
    pub(crate) async fn native_notify_mark_read(
        &self,
        req: NotifyMarkReadReq,
    ) -> ControlResult<()> {
        self.with_db(move |db| db.mark_notification_read(req.id).map(|_| ()))
            .await
    }

    /// `notify.mark_all_read`: the DB half of `handlers::attention::mark_all_read`.
    /// Scoped, it clears what the repository's inbox shows; unscoped, every row.
    /// Derived needs-you signals (a failing CI run) are not stored rows, so they
    /// are not acknowledged here: that is the client's attention model.
    pub(crate) async fn native_notify_mark_all_read(
        &self,
        req: NotifyMarkAllReadReq,
    ) -> ControlResult<()> {
        let repo_root = match &req.worktree {
            Some(worktree) => {
                require_absolute(worktree, "notify.mark_all_read")?;
                self.confine_worktree(worktree).await?;
                let wt = PathBuf::from(worktree);
                Some(
                    tokio::task::spawn_blocking(move || {
                        thegn_core::repo::main_worktree(&wt).unwrap_or(wt)
                    })
                    .await
                    .map_err(|e| join_error("notify.mark_all_read", e))?,
                )
            }
            None => None,
        };
        self.with_db(move |db| match repo_root {
            Some(root) => {
                let paths: Vec<String> = crate::hydrate::repo_worktree_paths(db, &root)
                    .into_iter()
                    .collect();
                // Cover exactly what the inbox shows, including rows tagged with
                // a path no workspace knows (THE-68).
                let all_known: Vec<String> = thegn_core::notification_scope::registry_known_paths(
                    db.worktrees()?
                        .iter()
                        .map(|w| (w.worktree.as_str(), w.repo_root.as_str())),
                )
                .into_iter()
                .collect();
                db.mark_notifications_read_scoped(&paths, &all_known)?;
                for path in &paths {
                    db.clear_session_attention_for_worktree(path)?;
                }
                Ok(())
            }
            None => {
                db.mark_all_notifications_read()?;
                db.clear_all_session_attention()
            }
        })
        .await
    }
}

fn folder_missing(name: &str, repo: &str) -> anyhow::Error {
    anyhow::Error::new(ControlError::NotFound(format!(
        "no folder {name} in {repo}"
    )))
}

/// The DB half of a worktree move: folder membership first, then the order.
fn reorder_worktree(
    db: &thegn_core::db::Db,
    worktree: &str,
    before: Option<&str>,
    folder: Option<&str>,
    direction: Option<ReorderDirection>,
) -> anyhow::Result<()> {
    let rows = db.worktrees()?;
    let row = find_worktree(&rows, worktree).ok_or_else(|| {
        anyhow::Error::new(ControlError::NotFound(format!(
            "worktree not registered with thegn: {worktree}"
        )))
    })?;
    let target_folder = match folder {
        Some(name) => Some(
            folder_named(&db.folders_for_workspace(&row.repo_root)?, name)
                .ok_or_else(|| folder_missing(name, &row.repo_root))?
                .folder_id,
        ),
        None => None,
    };
    let order: Vec<(String, Option<i64>)> = rows
        .iter()
        .filter(|r| r.repo_root == row.repo_root)
        .map(|r| (r.worktree.clone(), r.folder_id))
        .collect();
    if direction.is_some() {
        // A pinned direction is a move within one run: the row's own.
        if row.folder_id != target_folder {
            return Err(anyhow::Error::new(ControlError::InvalidArgument(
                "sidebar.reorder: a pinned direction cannot change the worktree's folder".into(),
            )));
        }
        let run: Vec<&str> = order
            .iter()
            .filter(|(_, folder)| *folder == target_folder)
            .map(|(path, _)| path.as_str())
            .collect();
        let anchor = match before {
            Some(path) => Some(
                find_worktree(&rows, path)
                    .map(|r| r.worktree.as_str())
                    .ok_or_else(|| {
                        anyhow::Error::new(ControlError::NotFound(format!(
                            "worktree not registered with thegn: {path}"
                        )))
                    })?,
            ),
            None => None,
        };
        check_direction(&run, &row.worktree.as_str(), anchor.as_ref(), direction)?;
    }
    let new_order =
        plan_worktree_order(&order, &row.repo_root, &row.worktree, before, target_folder)
            .map_err(|refusal| anyhow::Error::new(ControlError::from(refusal)))?;
    if row.folder_id != target_folder {
        db.set_worktree_folder(&row.worktree, target_folder)?;
    }
    db.set_worktree_order(&new_order)
}

/// Whether placing `moved` before `before` (last when `None`) in `items`
/// moves it in `direction`. Placing before the item that already follows it,
/// or last when it is last, moves nothing, which matches neither direction.
pub(crate) fn moves_in_direction<T: PartialEq>(
    items: &[T],
    moved: &T,
    before: Option<&T>,
    direction: ReorderDirection,
) -> bool {
    let Some(current) = items.iter().position(|item| item == moved) else {
        return false;
    };
    let target = match before {
        Some(anchor) => match items.iter().position(|item| item == anchor) {
            Some(at) => at,
            None => return false,
        },
        None => items.len(),
    };
    // Placed before index `target`, the row lands at `target`, or one less
    // when it was ahead of that index and its own slot closes up.
    let landing = if target <= current {
        target
    } else {
        target - 1
    };
    match direction {
        ReorderDirection::Up => landing < current,
        ReorderDirection::Down => landing > current,
    }
}

/// The refusal for a placement that does not move the row the way the request
/// pinned. `Ok` when nothing is pinned.
fn check_direction<T: PartialEq>(
    items: &[T],
    moved: &T,
    before: Option<&T>,
    direction: Option<ReorderDirection>,
) -> anyhow::Result<()> {
    let Some(direction) = direction else {
        return Ok(());
    };
    if moves_in_direction(items, moved, before, direction) {
        return Ok(());
    }
    Err(anyhow::Error::new(ControlError::InvalidArgument(format!(
        "sidebar.reorder: that placement does not move the row {}",
        match direction {
            ReorderDirection::Up => "up",
            ReorderDirection::Down => "down",
        }
    ))))
}

fn op_label(op: GitSyncOp) -> &'static str {
    match op {
        GitSyncOp::Push => "push",
        GitSyncOp::Pull => "pull",
        GitSyncOp::Fetch => "fetch",
    }
}

/// Unwrap a typed [`ControlError`] that travelled through `with_db` as an
/// `anyhow` error (which wraps every failure as `Internal`).
fn typed(error: ControlError) -> ControlError {
    match error {
        ControlError::Internal(inner) => match inner.downcast::<ControlError>() {
            Ok(typed) => typed,
            Err(inner) => ControlError::Internal(inner),
        },
        other => other,
    }
}

/// The blocking body of `git.diff`.
pub(super) fn diff_blocking(query: GitDiffQuery) -> ControlResult<GitDiffReply> {
    let precondition = |m: String| ControlError::FailedPrecondition(m);
    let loc = thegn_core::remote::GitLoc::for_worktree_op(Path::new(&query.worktree), "git.diff")
        .map_err(precondition)?;
    let against = query.against.unwrap_or(GitDiffAgainst::Base);
    let base = match query.base.clone() {
        Some(base) => base,
        None if against == GitDiffAgainst::Base => {
            crate::cmd::diff::default_branch_checked(&loc).map_err(precondition)?
        }
        None => "HEAD".to_owned(),
    };
    let target = if against == GitDiffAgainst::Base {
        crate::cmd::diff::resolve_target(&loc, &base).map_err(|error| {
            let message = format!("{error:#}");
            if message.starts_with("unknown base ref") {
                ControlError::InvalidArgument(message)
            } else {
                ControlError::FailedPrecondition(message)
            }
        })?
    } else if against == GitDiffAgainst::Head {
        "HEAD".to_owned()
    } else {
        "INDEX".to_owned()
    };
    let mut args = vec![
        "--literal-pathspecs",
        "-c",
        "diff.noprefix=false",
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--find-renames",
        "-U3",
    ];
    match against {
        GitDiffAgainst::Index => {}
        GitDiffAgainst::Head => {
            args.push("--cached");
            args.push("HEAD");
        }
        GitDiffAgainst::Base => args.push(&target),
    }
    if let Some(path) = query.path.as_deref() {
        args.push("--");
        args.push(path);
    }
    let raw = loc
        .git_text(&args)
        .map_err(|e| ControlError::FailedPrecondition(format!("git diff failed: {e}")))?;
    let mut tree_args = args.clone();
    if let Some(unified) = tree_args.iter_mut().find(|arg| **arg == "-U3") {
        *unified = "--raw";
    }
    let tree_state = loc
        .git_text(&tree_args)
        .map_err(|e| ControlError::FailedPrecondition(format!("git diff tree ids failed: {e}")))?;
    let stage_target = match against {
        GitDiffAgainst::Index => "Unstaged",
        GitDiffAgainst::Head => "Staged",
        GitDiffAgainst::Base => "Base",
    };
    let diff_id = thegn_core::util::hex_lower(Sha256::digest(
        format!(
            "{stage_target}\0{}\0{}\0{}\0{}\0{}",
            query.worktree,
            target,
            query.path.as_deref().unwrap_or("*"),
            tree_state,
            raw
        )
        .as_bytes(),
    ));
    let diff = parse_unified_diff(&raw);
    let mut reply = GitDiffReply {
        worktree: query.worktree.clone(),
        diff_id,
        base,
        target,
        total_files: diff.files.len(),
        files: Vec::new(),
        next_offset: None,
        file: None,
    };
    match query.path {
        Some(path) => {
            let file = diff
                .files
                .iter()
                .find(|f| f.path == path)
                .or_else(|| diff.files.first())
                .ok_or_else(|| ControlError::NotFound(format!("no changes in {path}")))?;
            let limit = query
                .limit
                .unwrap_or(DIFF_HUNK_PAGE)
                .clamp(1, DIFF_HUNK_PAGE);
            let mut body = hunk_page(file, query.offset, limit, DIFF_BODY_BUDGET);
            if !loc.is_remote() {
                body.blob =
                    super::cr1_rows::worktree_blob(&loc, Path::new(&query.worktree), &file.path)
                        .unwrap_or_default();
            }
            reply.file = Some(body);
        }
        None => {
            let limit = query
                .limit
                .unwrap_or(DIFF_FILE_PAGE)
                .clamp(1, DIFF_FILE_PAGE);
            let (mut files, next) = list_page(&diff.files, query.offset, limit);
            let paths: Vec<&str> = files.iter().map(|file| file.path.as_str()).collect();
            let blobs = super::cr1_rows::worktree_blobs(&loc, Path::new(&query.worktree), &paths);
            for (file, blob) in files.iter_mut().zip(blobs) {
                file.blob = blob;
            }
            reply.files = files;
            reply.next_offset = next;
        }
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_placement_moves_a_row_only_the_way_it_really_moves_it() {
        use ReorderDirection::{Down, Up};
        let items = ["a", "b", "c", "d"];
        let moves = |moved: &str, before: Option<&str>, direction| {
            moves_in_direction(&items, &moved, before.as_ref(), direction)
        };
        // c before b: up. c before a: up. c last: down. c before d: nowhere.
        assert!(moves("c", Some("b"), Up));
        assert!(moves("c", Some("a"), Up));
        assert!(!moves("c", Some("b"), Down));
        assert!(moves("c", None, Down));
        assert!(!moves("c", None, Up));
        assert!(
            !moves("c", Some("d"), Up) && !moves("c", Some("d"), Down),
            "no-op"
        );
        assert!(
            !moves("d", None, Up) && !moves("d", None, Down),
            "last stays last"
        );
        // Unknown names move nothing.
        assert!(!moves("zz", None, Down));
        assert!(!moves("c", Some("zz"), Up));
    }

    use super::*;
    use crate::daemon::service::tests::service_with_config;
    use thegn_core::forge::model::{DiffHunk, DiffLine};

    fn line(kind: DiffLineKind, text: &str) -> DiffLine {
        DiffLine {
            kind,
            text: text.into(),
            new_lineno: Some(1),
            old_lineno: Some(1),
        }
    }

    fn file(path: &str, hunks: usize, lines_per_hunk: usize, text: &str) -> DiffFile {
        DiffFile {
            path: path.into(),
            old_path: None,
            is_submodule: false,
            hunks: (0..hunks)
                .map(|i| DiffHunk {
                    header: format!("@@ -{i},1 +{i},1 @@"),
                    lines: (0..lines_per_hunk)
                        .map(|n| {
                            line(
                                if n % 2 == 0 {
                                    DiffLineKind::Add
                                } else {
                                    DiffLineKind::Del
                                },
                                text,
                            )
                        })
                        .collect(),
                })
                .collect(),
        }
    }

    fn order(rows: &[(&str, Option<i64>)]) -> Vec<(String, Option<i64>)> {
        rows.iter().map(|(p, f)| ((*p).to_owned(), *f)).collect()
    }

    #[test]
    fn ref_and_path_validation_refuse_what_git_would_read_as_an_option_or_escape() {
        for bad in ["", "-x", "--output=/etc/passwd", "a\nb", "  "] {
            assert!(check_ref(bad, "base").is_err(), "{bad:?}");
        }
        assert!(check_ref("origin/main", "base").is_ok());
        for bad in ["", "/etc/passwd", "../x", "a/../../x", "a\0b"] {
            assert!(check_rel_path(bad).is_err(), "{bad:?}");
        }
        assert!(check_rel_path("src/a.rs").is_ok());
        assert!(require_absolute("rel/x", "v").is_err());
        assert!(require_absolute("/x", "v").is_ok());
    }

    #[test]
    fn the_file_listing_pages_and_counts_lines() {
        let files: Vec<DiffFile> = (0..5).map(|i| file(&format!("f{i}"), 2, 4, "x")).collect();
        let (page, next) = list_page(&files, 0, 2);
        assert_eq!(page.len(), 2);
        assert_eq!(next, Some(2));
        assert_eq!(
            (page[0].additions, page[0].deletions, page[0].hunks),
            (4, 4, 2)
        );
        let (last, next) = list_page(&files, 4, 2);
        assert_eq!((last.len(), next), (1, None));
        let (beyond, next) = list_page(&files, 99, 2);
        assert!(beyond.is_empty() && next.is_none());
    }

    #[test]
    fn a_hunk_page_stays_inside_its_budget_and_says_where_to_continue() {
        let f = file("big", 10, 10, &"y".repeat(100));
        // Each hunk costs 10 * (100 + 16) = 1160 bytes: three fit in 4000.
        let page = hunk_page(&f, 0, 200, 4000);
        assert_eq!(page.hunks.len(), 3);
        assert_eq!(page.next_offset, Some(3));
        assert_eq!(page.total_hunks, 10);
        assert!(page.hunks.iter().all(|h| !h.truncated));
        let next = hunk_page(&f, 3, 200, 4000);
        assert_eq!(next.hunks.len(), 3);
        assert_eq!(next.hunks[0].header, "@@ -3,1 +3,1 @@");
        let tail = hunk_page(&f, 9, 200, 4000);
        assert_eq!((tail.hunks.len(), tail.next_offset), (1, None));
        // `limit` caps hunks even under budget.
        assert_eq!(hunk_page(&f, 0, 2, usize::MAX).hunks.len(), 2);
    }

    #[test]
    fn one_oversized_hunk_is_cut_and_marked_rather_than_refused() {
        let f = file("huge", 1, 100, &"z".repeat(1000));
        let page = hunk_page(&f, 0, 200, 5000);
        assert_eq!(page.hunks.len(), 1);
        assert!(page.hunks[0].truncated);
        assert!(page.hunks[0].lines.len() < 100 && !page.hunks[0].lines.is_empty());
        assert_eq!(page.next_offset, None);
    }

    #[test]
    fn worktree_order_plans_cover_run_edges_folders_and_the_home_anchor() {
        let rows = order(&[
            ("/r", None),
            ("/a", None),
            ("/b", Some(1)),
            ("/c", None),
            ("/d", Some(1)),
        ]);
        let plan = |moved, before, folder| plan_worktree_order(&rows, "/r", moved, before, folder);
        // Before a sibling in the same run.
        assert_eq!(
            plan("/c", Some("/a"), None).unwrap(),
            ["/r", "/c", "/a", "/b", "/d"]
        );
        // To the end of the loose run: after the last loose worktree.
        assert_eq!(
            plan("/a", None, None).unwrap(),
            ["/r", "/b", "/c", "/a", "/d"]
        );
        // Into a folder, before a member.
        assert_eq!(
            plan("/a", Some("/d"), Some(1)).unwrap(),
            ["/r", "/b", "/c", "/a", "/d"]
        );
        // Into a folder at its end.
        assert_eq!(
            plan("/a", None, Some(1)).unwrap(),
            ["/r", "/b", "/c", "/d", "/a"]
        );
        // Into an empty folder: appended.
        assert_eq!(
            plan("/a", None, Some(9)).unwrap(),
            ["/r", "/b", "/c", "/d", "/a"]
        );
        assert_eq!(plan("/r", None, None), Err(OrderRefusal::Home));
        assert_eq!(plan("/a", Some("/r"), None), Err(OrderRefusal::Home));
        assert_eq!(
            plan("/a", Some("/d"), None),
            Err(OrderRefusal::BeforeNotInRun("/d".into())),
            "/d is in folder 1, not the loose list"
        );
        assert_eq!(
            plan("/zz", None, None),
            Err(OrderRefusal::UnknownWorktree("/zz".into()))
        );
    }

    #[test]
    fn simple_order_moves_before_an_anchor_or_to_the_end() {
        let items = [1, 2, 3, 4];
        assert_eq!(
            plan_simple_order(&items, &4, Some(&2)),
            Some(vec![1, 4, 2, 3])
        );
        assert_eq!(plan_simple_order(&items, &1, None), Some(vec![2, 3, 4, 1]));
        assert_eq!(plan_simple_order(&items, &9, None), None);
        assert_eq!(plan_simple_order(&items, &1, Some(&9)), None);
    }

    #[test]
    fn requested_base_prefers_the_explicit_base_then_the_template() {
        let mut cfg = thegn_core::config::Config::default();
        cfg.worktree_templates
            .push(thegn_core::config::WorktreeTemplate {
                name: "hotfix".into(),
                base: Some("release".into()),
                ..Default::default()
            });
        assert_eq!(requested_base(&cfg, None, None).unwrap(), None);
        assert_eq!(
            requested_base(&cfg, None, Some("hotfix"))
                .unwrap()
                .as_deref(),
            Some("release")
        );
        assert_eq!(
            requested_base(&cfg, Some(" dev "), Some("hotfix"))
                .unwrap()
                .as_deref(),
            Some("dev")
        );
        assert!(matches!(
            requested_base(&cfg, None, Some("nope")),
            Err(ControlError::NotFound(_))
        ));
    }

    #[test]
    fn pool_messages_are_classified_and_the_success_prose_is_pinned_to_the_host_fn() {
        assert_eq!(
            classify_pool_message("warm pool target: 3 spare(s)").unwrap(),
            3
        );
        assert!(matches!(
            classify_pool_message("warm pool: only for provider (remote) workspaces"),
            Err(ControlError::FailedPrecondition(_))
        ));
        assert!(matches!(
            classify_pool_message("warm pool: persist failed: disk"),
            Err(ControlError::Internal(_))
        ));
        // The real host function, on a local worktree: its refusal prose is the
        // FailedPrecondition arm, and `adjust_pool_target`'s success line is
        // what `classify_pool_message` parses (pinned by its own test there).
        let db = thegn_core::db::Db::open_memory().unwrap();
        db.put_worktree("r/x", "/r", "/r/x", "x", None, None)
            .unwrap();
        let message = crate::handlers::provision::adjust_pool_target(
            &db,
            &thegn_core::config::Config::default(),
            "/r/x",
            1,
        );
        assert!(matches!(
            classify_pool_message(&message),
            Err(ControlError::FailedPrecondition(_))
        ));
    }

    #[test]
    fn git_sync_results_map_to_typed_refusals() {
        use crate::gitmut::GitOpResult;
        assert!(sync_outcome(GitSyncOp::Fetch, GitOpResult::Ok(None)).is_ok());
        assert!(matches!(
            sync_outcome(GitSyncOp::Pull, GitOpResult::Err("boom".into())),
            Err(ControlError::FailedPrecondition(m)) if m == "boom"
        ));
        match sync_outcome(
            GitSyncOp::Push,
            GitOpResult::NoUpstream {
                remote: "origin".into(),
                branch: "feat".into(),
            },
        ) {
            Err(ControlError::FailedPrecondition(m)) => {
                assert!(m.contains("git push -u origin feat"), "{m}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn overlapping_git_mutations_for_one_worktree_are_refused() {
        let worktree = "/tmp/thegn-git-mutation-overlap-test";
        let first = reserve_git_mutation(worktree).unwrap();
        assert!(matches!(
            reserve_git_mutation(worktree),
            Err(ControlError::FailedPrecondition(_))
        ));
        drop(first);
        assert!(reserve_git_mutation(worktree).is_ok());
    }

    #[tokio::test]
    async fn dropped_git_request_keeps_reservation_until_blocking_work_ends() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().to_string_lossy().into_owned();
        let reservation = reserve_git_mutation(&worktree).unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (finish_tx, finish_rx) = std::sync::mpsc::channel();
        let task = spawn_git_mutation(Some(reservation), move || {
            // Fake slow git fixture: hold the bounded blocking runner open
            // until the test releases it, without launching a raw process.
            started_tx.send(()).unwrap();
            finish_rx.recv().unwrap();
        });
        started_rx.recv().unwrap();

        // A disconnected HTTP caller drops its wait handle; the blocking work
        // still owns the reservation.
        drop(task);
        assert!(matches!(
            reserve_git_mutation(&worktree),
            Err(ControlError::FailedPrecondition(_))
        ));

        finish_tx.send(()).unwrap();
        // Wait until the blocking closure has returned and dropped its guard.
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                if reserve_git_mutation(&worktree).is_ok() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("reservation releases when the blocking work returns");
        assert!(reserve_git_mutation(&worktree).is_ok());
    }

    #[tokio::test]
    async fn git_deadline_does_not_release_reservation_before_work_ends() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().to_string_lossy().into_owned();
        let reservation = reserve_git_mutation(&worktree).unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (finish_tx, finish_rx) = std::sync::mpsc::channel();
        let mut task = spawn_git_mutation(Some(reservation), move || {
            started_tx.send(()).unwrap();
            finish_rx.recv().unwrap();
        });
        started_rx.recv().unwrap();

        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(1), &mut task)
                .await
                .is_err()
        );
        assert!(matches!(
            reserve_git_mutation(&worktree),
            Err(ControlError::FailedPrecondition(_))
        ));

        finish_tx.send(()).unwrap();
        task.await.unwrap();
        assert!(reserve_git_mutation(&worktree).is_ok());
    }

    // --- service-level, against an in-memory registry and real git repos ---

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture: build a real repository in a temp dir"
    )]
    fn git(path: &Path, args: &[&str]) {
        let status = thegn_core::util::git_cmd(path)
            .args([
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?}");
    }

    /// A committed repository with one registered feature worktree.
    struct Rig {
        _state: crate::daemon::support::IsolatedState,
        _dir: tempfile::TempDir,
        repo: PathBuf,
        svc: DaemonService,
    }

    async fn rig() -> Rig {
        let state = crate::daemon::support::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().canonicalize().unwrap().join("app");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "--initial-branch=main"]);
        std::fs::write(repo.join("a.txt"), "one\ntwo\n").unwrap();
        git(&repo, &["add", "a.txt"]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        let mut cfg = thegn_core::config::Config::default();
        cfg.bundle.insert("work".into(), Default::default());
        let (svc, _rx) = service_with_config(0, cfg);
        let root = repo.display().to_string();
        svc.with_db(move |db| {
            db.put_workspace(&root, "app", "repo")?;
            db.put_worktree("app/home", &root, &root, "main", None, None)?;
            Ok(())
        })
        .await
        .unwrap();
        Rig {
            _state: state,
            _dir: dir,
            repo,
            svc,
        }
    }

    impl Rig {
        fn root(&self) -> String {
            self.repo.display().to_string()
        }
    }

    #[tokio::test]
    async fn git_diff_lists_files_then_serves_one_files_hunks() {
        let r = rig().await;
        std::fs::write(r.repo.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(r.repo.join("b.txt"), "new\n").unwrap();
        git(&r.repo, &["add", "b.txt"]);
        let listing = r
            .svc
            .git_diff(GitDiffQuery {
                worktree: r.root(),
                ..Default::default()
            })
            .await
            .unwrap();
        // Main resolves the base to a full ref.
        assert_eq!(listing.base, "refs/heads/main");
        assert_eq!(listing.total_files, 2, "{listing:?}");
        let a = listing.files.iter().find(|f| f.path == "a.txt").unwrap();
        assert_eq!((a.additions, a.deletions, a.hunks), (1, 0, 1));
        assert!(listing.file.is_none());

        let one = r
            .svc
            .git_diff(GitDiffQuery {
                worktree: r.root(),
                path: Some("a.txt".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        let body = one.file.expect("a file body");
        assert_eq!(body.total_hunks, 1);
        assert!(
            body.hunks[0]
                .lines
                .iter()
                .any(|l| l.text == "three" && l.kind == GitDiffLineKind::Add)
        );
        assert!(one.files.is_empty());
    }

    #[tokio::test]
    async fn git_diff_refuses_unsafe_and_unregistered_input_before_running_git() {
        let r = rig().await;
        let q = |base: Option<&str>, path: Option<&str>, worktree: String| GitDiffQuery {
            worktree,
            base: base.map(str::to_owned),
            path: path.map(str::to_owned),
            ..Default::default()
        };
        for query in [
            q(Some("--output=/tmp/x"), None, r.root()),
            q(None, Some("../etc/passwd"), r.root()),
            q(None, None, "relative".into()),
        ] {
            let error = r.svc.git_diff(query).await.unwrap_err();
            assert!(
                matches!(error, ControlError::InvalidArgument(_)),
                "{error:?}"
            );
        }
        let error = r
            .svc
            .git_diff(q(None, None, "/not/registered".into()))
            .await
            .unwrap_err();
        assert!(matches!(error, ControlError::NotFound(_)), "{error:?}");
        let error = r
            .svc
            .git_diff(q(Some("nope-branch"), None, r.root()))
            .await
            .unwrap_err();
        assert!(
            matches!(error, ControlError::InvalidArgument(_)),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn git_sync_fetch_runs_and_a_push_without_a_remote_is_a_typed_refusal() {
        let r = rig().await;
        // No remote at all: git's own refusal comes back typed, never a panic.
        let error = r
            .svc
            .git_sync(GitSyncReq {
                worktree: r.root(),
                op: GitSyncOp::Push,
            })
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                ControlError::FailedPrecondition(_) | ControlError::Conflict(_)
            ),
            "{error:?}"
        );
        let error = r
            .svc
            .git_sync(GitSyncReq {
                worktree: "/not/registered".into(),
                op: GitSyncOp::Fetch,
            })
            .await
            .unwrap_err();
        assert!(matches!(error, ControlError::NotFound(_)), "{error:?}");
    }

    #[tokio::test]
    async fn bindings_round_trip_through_the_same_writes_as_the_pickers() {
        let r = rig().await;
        let set = |name: Option<&str>| BindingSetReq {
            worktree: r.root(),
            kind: BindingKind::Bundle,
            provider: None,
            name: name.map(str::to_owned),
        };
        let before = r
            .svc
            .bindings_list(BindingsQuery {
                worktree: r.root(),
                provider: None,
                account: None,
            })
            .await
            .unwrap();
        assert_eq!(before.bundles.active, None);
        assert_eq!(
            before.verification, None,
            "inventory reads do not verify accounts"
        );
        assert_eq!(before.bundles.names, ["work"]);
        assert!(!before.accounts.is_empty(), "every provider is listed");

        let after = r.svc.bindings_set(set(Some("work"))).await.unwrap();
        assert_eq!(after.bundles.active.as_deref(), Some("work"));
        let cleared = r.svc.bindings_set(set(None)).await.unwrap();
        assert_eq!(cleared.bundles.active, None);

        for bad in [
            set(Some("ghost")),
            BindingSetReq {
                worktree: r.root(),
                kind: BindingKind::Account,
                provider: None,
                name: Some("a".into()),
            },
            BindingSetReq {
                worktree: r.root(),
                kind: BindingKind::Account,
                provider: Some("claude".into()),
                name: None,
            },
            BindingSetReq {
                worktree: r.root(),
                kind: BindingKind::Identity,
                provider: Some("claude".into()),
                name: None,
            },
        ] {
            let error = r.svc.bindings_set(bad).await.unwrap_err();
            assert!(
                matches!(
                    error,
                    ControlError::InvalidArgument(_) | ControlError::NotFound(_)
                ),
                "{error:?}"
            );
        }
    }

    #[tokio::test]
    async fn workspaces_list_add_and_remove_keep_files_and_tombstone() {
        let r = rig().await;
        let other = r.repo.parent().unwrap().join("other");
        std::fs::create_dir_all(&other).unwrap();
        git(&other, &["init", "-q", "--initial-branch=main"]);
        let other_s = other.display().to_string();

        let added = r
            .svc
            .workspace_add(WorkspaceAddReq {
                path: other_s.clone(),
            })
            .await
            .unwrap();
        assert_eq!(
            (added.repo_path.as_str(), added.kind.as_str()),
            (other_s.as_str(), "repo")
        );
        let listed = r.svc.workspaces_list().await.unwrap();
        assert_eq!(listed.len(), 2);

        for bad in ["relative/dir", "https://example.com/x.git", "/no/such/dir"] {
            let error = r
                .svc
                .workspace_add(WorkspaceAddReq { path: bad.into() })
                .await
                .unwrap_err();
            assert!(
                matches!(error, ControlError::InvalidArgument(_)),
                "{bad}: {error:?}"
            );
        }
        let plain = r.repo.parent().unwrap().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let error = r
            .svc
            .workspace_add(WorkspaceAddReq {
                path: plain.display().to_string(),
            })
            .await
            .unwrap_err();
        assert!(
            matches!(error, ControlError::FailedPrecondition(_)),
            "{error:?}"
        );

        let removed = r
            .svc
            .workspace_remove(WorkspaceRemoveReq {
                repo: other_s.clone(),
            })
            .await
            .unwrap();
        assert_eq!(removed.repo, other_s);
        assert!(other.exists(), "removal keeps the files");
        assert_eq!(r.svc.workspaces_list().await.unwrap().len(), 1);
        let error = r
            .svc
            .workspace_remove(WorkspaceRemoveReq { repo: other_s })
            .await
            .unwrap_err();
        assert!(matches!(error, ControlError::NotFound(_)), "{error:?}");
    }

    #[tokio::test]
    async fn worktree_remove_closes_without_touching_files_and_refuses_home_and_dirty_deletes() {
        let r = rig().await;
        let wt = r.repo.parent().unwrap().join("app-feat");
        git(
            &r.repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feat",
                &wt.display().to_string(),
            ],
        );
        let (root, wt_s) = (r.root(), wt.display().to_string());
        let wt_row = wt_s.clone();
        r.svc
            .with_db(move |db| db.put_worktree("app/feat", &root, &wt_row, "feat", None, None))
            .await
            .unwrap();

        let error = r
            .svc
            .worktree_remove(WorktreeRemoveReq {
                worktree: r.root(),
                delete_files: false,
                force: false,
            })
            .await
            .unwrap_err();
        assert!(
            matches!(error, ControlError::InvalidArgument(_)),
            "home: {error:?}"
        );

        std::fs::write(wt.join("dirty.txt"), "x").unwrap();
        git(&wt, &["add", "dirty.txt"]);
        let error = r
            .svc
            .worktree_remove(WorktreeRemoveReq {
                worktree: wt_s.clone(),
                delete_files: true,
                force: false,
            })
            .await
            .unwrap_err();
        assert!(
            matches!(&error, ControlError::FailedPrecondition(m) if m.contains("force")),
            "{error:?}"
        );
        assert!(wt.exists());

        let reply = r
            .svc
            .worktree_remove(WorktreeRemoveReq {
                worktree: wt_s.clone(),
                delete_files: false,
                force: false,
            })
            .await
            .unwrap();
        assert!(!reply.deleted_files);
        assert!(wt.exists(), "close keeps the checkout");
        let error = r
            .svc
            .worktree_remove(WorktreeRemoveReq {
                worktree: wt_s,
                delete_files: false,
                force: false,
            })
            .await
            .unwrap_err();
        assert!(
            matches!(error, ControlError::NotFound(_)),
            "closed: {error:?}"
        );
    }

    /// Add a registered `feat` worktree next to the rig's repository. The
    /// removal transaction opens the on-disk registry, so seed that one too.
    async fn feature_worktree(r: &Rig) -> PathBuf {
        let wt = r.repo.parent().unwrap().join("app-feat");
        let wt_s = wt.display().to_string();
        git(&r.repo, &["worktree", "add", "-q", "-b", "feat", &wt_s]);
        let root = r.root();
        let seed = move |db: &thegn_core::db::Db| -> anyhow::Result<()> {
            db.put_worktree("app/feat", &root, &wt_s, "feat", None, None)?;
            thegn_core::repo::repo_slug_with_checked(db, Path::new(&root))?;
            Ok(())
        };
        seed(&thegn_core::db::Db::open().unwrap()).unwrap();
        r.svc.with_db(move |db| seed(db)).await.unwrap();
        wt
    }

    /// Put a live session opened for `wt` in the table; the caller plays its
    /// actor through the returned mailbox.
    async fn live_session(
        r: &Rig,
        id: &str,
        wt: &Path,
    ) -> tokio::sync::mpsc::Receiver<crate::daemon::session::SessionMsg> {
        let (msg_tx, msg_rx) = tokio::sync::mpsc::channel(4);
        let mut entry = crate::daemon::service::tests::shutdown_test_entry(msg_tx);
        entry.meta.id = id.into();
        entry.meta.worktree = Some(wt.display().to_string());
        r.svc.sessions.lock().await.insert(id.into(), entry);
        msg_rx
    }

    fn delete_req(wt: &Path, force: bool) -> WorktreeRemoveReq {
        WorktreeRemoveReq {
            worktree: wt.display().to_string(),
            delete_files: true,
            force,
        }
    }

    #[tokio::test]
    async fn worktree_delete_ends_a_live_session_before_it_removes_the_directory() {
        use crate::daemon::session::SessionMsg;
        let r = rig().await;
        let wt = feature_worktree(&r).await;
        let mut mailbox = live_session(&r, "s1", &wt).await;
        let sessions = std::sync::Arc::clone(&r.svc.sessions);
        let checkout = wt.clone();
        let actor = tokio::spawn(async move {
            assert!(matches!(mailbox.recv().await, Some(SessionMsg::Kill)));
            // A teardown that takes a while: the files must outlive all of it.
            tokio::time::sleep(Duration::from_millis(200)).await;
            let mut table = sessions.lock().await;
            let checkout_was_there = checkout.join("a.txt").exists();
            table.remove("s1");
            checkout_was_there
        });

        let reply = r.svc.worktree_remove(delete_req(&wt, false)).await.unwrap();

        assert!(reply.deleted_files);
        assert!(!wt.exists(), "the checkout is deleted");
        assert!(
            actor.await.unwrap(),
            "the checkout was deleted under a live session"
        );
    }

    #[tokio::test]
    async fn worktree_delete_refused_as_dirty_leaves_its_session_running() {
        let r = rig().await;
        let wt = feature_worktree(&r).await;
        let mut mailbox = live_session(&r, "s1", &wt).await;
        std::fs::write(wt.join("dirty.txt"), "x").unwrap();

        let error = r
            .svc
            .worktree_remove(delete_req(&wt, false))
            .await
            .unwrap_err();

        assert!(
            matches!(&error, ControlError::FailedPrecondition(m) if m.contains("uncommitted")),
            "{error:?}"
        );
        assert!(wt.exists());
        assert!(
            mailbox.try_recv().is_err(),
            "the session was not asked to end"
        );
        assert!(r.svc.sessions.lock().await.contains_key("s1"));
    }

    /// The same order holds for the third refusal: a delete that loses to one
    /// already running must not end the worktree's sessions.
    #[tokio::test]
    async fn worktree_delete_refused_as_already_running_leaves_its_session_running() {
        let r = rig().await;
        let wt = feature_worktree(&r).await;
        let mut mailbox = live_session(&r, "s1", &wt).await;
        let _claim = crate::worktree_lifecycle::try_scoped_destroy_path(&wt).unwrap();

        let error = r
            .svc
            .worktree_remove(delete_req(&wt, true))
            .await
            .unwrap_err();

        assert!(matches!(error, ControlError::Conflict(_)), "{error:?}");
        assert!(
            mailbox.try_recv().is_err(),
            "the session was not asked to end"
        );
    }

    #[tokio::test]
    async fn worktree_delete_names_a_session_that_does_not_end_unless_forced() {
        let r = rig().await;
        let wt = feature_worktree(&r).await;
        // Its mailbox is open, but nothing ever acts on the kill.
        let _mailbox = live_session(&r, "stuck-7", &wt).await;
        let _other = live_session(&r, "elsewhere", &r.repo).await;
        tokio::time::pause();

        let error = r
            .svc
            .worktree_remove(delete_req(&wt, false))
            .await
            .unwrap_err();
        assert!(
            matches!(&error, ControlError::FailedPrecondition(m)
                if m.contains("stuck-7") && m.contains("force") && !m.contains("elsewhere")),
            "{error:?}"
        );
        assert!(wt.join("a.txt").exists(), "a refusal deletes nothing");

        let reply = r.svc.worktree_remove(delete_req(&wt, true)).await.unwrap();
        assert!(reply.deleted_files);
        assert!(!wt.exists(), "force deletes it anyway");
    }

    #[tokio::test]
    async fn sidebar_reorder_rewrites_the_registry_order_and_folder_membership() {
        use thegn_core::store::WorkspaceStore;
        let r = rig().await;
        let root = r.root();
        let paths: Vec<String> = ["a", "b", "c"]
            .iter()
            .map(|n| format!("{root}-{n}"))
            .collect();
        let rows = paths.clone();
        let repo = root.clone();
        r.svc
            .with_db(move |db| {
                // Registration is newest-first (main): register c, b, a so the
                // starting order is a, b, c.
                for (i, p) in rows.iter().enumerate().rev() {
                    db.put_worktree(&format!("app/{i}"), &repo, p, &format!("b{i}"), None, None)?;
                }
                db.create_folder(&repo, "F")?;
                Ok(())
            })
            .await
            .unwrap();
        let order_of = |svc: &DaemonService| {
            let repo = root.clone();
            let svc_db = svc.db.clone();
            async move {
                tokio::task::spawn_blocking(move || {
                    let db = svc_db.lock().unwrap();
                    db.worktrees()
                        .unwrap()
                        .into_iter()
                        .filter(|w| w.repo_root == repo && w.worktree != repo)
                        .map(|w| (w.worktree, w.folder_id.is_some()))
                        .collect::<Vec<_>>()
                })
                .await
                .unwrap()
            }
        };
        // c before a, loose.
        r.svc
            .sidebar_reorder(SidebarReorderReq::Worktree {
                worktree: paths[2].clone(),
                before: Some(paths[0].clone()),
                folder: None,
                direction: None,
            })
            .await
            .unwrap();
        let got: Vec<String> = order_of(&r.svc).await.into_iter().map(|(p, _)| p).collect();
        assert_eq!(got, [paths[2].clone(), paths[0].clone(), paths[1].clone()]);
        // a into folder F.
        r.svc
            .sidebar_reorder(SidebarReorderReq::Worktree {
                worktree: paths[0].clone(),
                before: None,
                folder: Some("F".into()),
                direction: None,
            })
            .await
            .unwrap();
        let filed: Vec<String> = order_of(&r.svc)
            .await
            .into_iter()
            .filter(|(_, in_folder)| *in_folder)
            .map(|(p, _)| p)
            .collect();
        assert_eq!(filed, [paths[0].clone()]);

        for bad in [
            SidebarReorderReq::Worktree {
                worktree: root.clone(),
                before: None,
                folder: None,
                direction: None,
            },
            SidebarReorderReq::Worktree {
                worktree: paths[1].clone(),
                before: Some(paths[0].clone()),
                folder: None,
                direction: None,
            },
            SidebarReorderReq::Worktree {
                worktree: paths[1].clone(),
                before: None,
                folder: Some("missing".into()),
                direction: None,
            },
            SidebarReorderReq::Folder {
                repo: root.clone(),
                folder: "missing".into(),
                before: None,
                direction: None,
            },
            SidebarReorderReq::Workspace {
                repo: "/no/such".into(),
                before: None,
                direction: None,
            },
        ] {
            let error = r.svc.sidebar_reorder(bad).await.unwrap_err();
            assert!(
                matches!(
                    error,
                    ControlError::InvalidArgument(_) | ControlError::NotFound(_)
                ),
                "{error:?}"
            );
        }
    }

    #[tokio::test]
    async fn notifications_mark_one_and_mark_all_scoped_and_unscoped() {
        use thegn_core::store::NotificationStore;
        let r = rig().await;
        let root = r.root();
        let count_unread = |svc: &DaemonService| {
            let db = svc.db.clone();
            async move {
                tokio::task::spawn_blocking(move || {
                    let db = db.lock().unwrap();
                    db.get_all_notifications(100)
                        .unwrap()
                        .into_iter()
                        .filter(|n| !n.read)
                        .count()
                })
                .await
                .unwrap()
            }
        };
        let seed_root = root.clone();
        let ids = r
            .svc
            .with_db(move |db| {
                let mk = |worktree: &str| db.put_notification("agent_done", "ref", "msg", worktree);
                Ok(vec![mk(&seed_root)?, mk("")?, mk("/elsewhere")?])
            })
            .await
            .unwrap();
        assert_eq!(count_unread(&r.svc).await, 3);
        r.svc
            .notify_mark_read(NotifyMarkReadReq { id: ids[0] })
            .await
            .unwrap();
        assert_eq!(count_unread(&r.svc).await, 2);
        r.svc
            .notify_mark_all_read(NotifyMarkAllReadReq {
                worktree: Some(root),
            })
            .await
            .unwrap();
        assert_eq!(
            count_unread(&r.svc).await,
            0,
            "the repo scope covers untagged and unknown paths"
        );
        let error = r
            .svc
            .notify_mark_all_read(NotifyMarkAllReadReq {
                worktree: Some("/not/registered".into()),
            })
            .await
            .unwrap_err();
        assert!(matches!(error, ControlError::NotFound(_)), "{error:?}");
        r.svc
            .notify_mark_all_read(NotifyMarkAllReadReq::default())
            .await
            .unwrap();
    }

    /// THE-4040: neither form of `notify.mark_all_read` retires a pending
    /// approval request, so `approvals.list` still reports it.
    #[tokio::test]
    async fn notify_mark_all_read_leaves_a_pending_approval_listed() {
        use thegn_core::store::NotificationStore;
        let r = rig().await;
        let root = r.root();
        let source =
            thegn_core::approval_request::source_ref("linear:THE-1", "land", &"a".repeat(40));
        let seed_root = root.clone();
        r.svc
            .with_db(move |db| {
                db.put_notification("agent_attention", &source, "approve?", &seed_root)?;
                Ok(())
            })
            .await
            .unwrap();
        let pending = |svc: &DaemonService| {
            let db = svc.db.clone();
            async move {
                tokio::task::spawn_blocking(move || {
                    let db = db.lock().unwrap();
                    crate::daemon::lead_caps::approvals::pending_with_ttl(
                        &db,
                        thegn_core::util::now_ms(),
                        0,
                        50,
                        None,
                    )
                    .unwrap()
                    .len()
                })
                .await
                .unwrap()
            }
        };
        assert_eq!(pending(&r.svc).await, 1);
        r.svc
            .notify_mark_all_read(NotifyMarkAllReadReq {
                worktree: Some(root),
            })
            .await
            .unwrap();
        assert_eq!(pending(&r.svc).await, 1, "scoped clear");
        r.svc
            .notify_mark_all_read(NotifyMarkAllReadReq::default())
            .await
            .unwrap();
        assert_eq!(pending(&r.svc).await, 1, "unscoped clear");
    }

    #[tokio::test]
    async fn git_unstage_and_discard_recheck_reviewed_file_hashes() {
        let r = rig().await;
        let root = r.root();
        std::fs::write(r.repo.join("a.txt"), "changed\ntwo\n").unwrap();
        git(&r.repo, &["add", "a.txt"]);
        let unstage = r
            .svc
            .git_unstage(thegn_svc::control::GitUnstageReq {
                worktree: root.clone(),
                paths: vec!["a.txt".into()],
                all: false,
            })
            .await
            .unwrap();
        assert_eq!(unstage.unstaged, 1);
        let loc = thegn_core::remote::GitLoc::for_worktree_op(&r.repo, "test").unwrap();
        assert!(
            loc.git_text(&["diff", "--cached", "--name-only"])
                .unwrap()
                .is_empty()
        );

        let hash = loc.git_text(&["hash-object", "--", "a.txt"]).unwrap();
        let bad_confirm = r
            .svc
            .git_discard(thegn_svc::control::GitDiscardReq {
                worktree: root.clone(),
                files: vec![thegn_svc::control::GitDiscardFile {
                    path: "a.txt".into(),
                    untracked: false,
                    expected_blob: hash.clone(),
                }],
                confirm: "cancel".into(),
            })
            .await
            .unwrap_err();
        assert!(matches!(bad_confirm, ControlError::InvalidArgument(_)));
        let discarded = r
            .svc
            .git_discard(thegn_svc::control::GitDiscardReq {
                worktree: root.clone(),
                files: vec![thegn_svc::control::GitDiscardFile {
                    path: "a.txt".into(),
                    untracked: false,
                    expected_blob: hash.clone(),
                }],
                confirm: "discard".into(),
            })
            .await
            .unwrap();
        assert_eq!(discarded.discarded, 1);
        assert!(discarded.skipped.is_empty());
        assert_eq!(
            std::fs::read_to_string(r.repo.join("a.txt")).unwrap(),
            "one\ntwo\n"
        );

        std::fs::write(r.repo.join("a.txt"), "reviewed\ntwo\n").unwrap();
        let stale_hash = loc.git_text(&["hash-object", "--", "a.txt"]).unwrap();
        std::fs::write(r.repo.join("a.txt"), "newer\ntwo\n").unwrap();
        let refused = r
            .svc
            .git_discard(thegn_svc::control::GitDiscardReq {
                worktree: root,
                files: vec![thegn_svc::control::GitDiscardFile {
                    path: "a.txt".into(),
                    untracked: false,
                    expected_blob: stale_hash,
                }],
                confirm: "discard".into(),
            })
            .await
            .unwrap();
        assert_eq!(refused.discarded, 0);
        assert_eq!(refused.skipped.len(), 1);
        assert_eq!(
            std::fs::read_to_string(r.repo.join("a.txt")).unwrap(),
            "newer\ntwo\n"
        );
    }

    /// The blob a listing publishes is exactly what `git.discard` recomputes:
    /// a value read from `git.diff` (listing and one file) and `git.status` is
    /// accepted, and the same value is refused once the file's content changes.
    #[tokio::test]
    async fn a_listed_blob_is_accepted_by_discard_until_the_file_changes() {
        let r = rig().await;
        std::fs::write(r.repo.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        let diff = r
            .svc
            .git_diff(GitDiffQuery {
                worktree: r.root(),
                ..Default::default()
            })
            .await
            .unwrap();
        let listed = diff
            .files
            .iter()
            .find(|f| f.path == "a.txt")
            .unwrap()
            .blob
            .clone();
        assert_eq!(listed.len(), 40, "a git blob id: {listed:?}");
        let one = r
            .svc
            .git_diff(GitDiffQuery {
                worktree: r.root(),
                path: Some("a.txt".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(one.file.unwrap().blob, listed, "the one-file body agrees");
        let status = r.svc.git_status(&r.root()).await.unwrap();
        assert_eq!(
            status.iter().find(|f| f.path == "a.txt").unwrap().blob,
            listed,
            "git.status agrees"
        );

        let discard = |blob: String| thegn_svc::control::GitDiscardReq {
            worktree: r.root(),
            files: vec![thegn_svc::control::GitDiscardFile {
                path: "a.txt".into(),
                untracked: false,
                expected_blob: blob,
            }],
            confirm: "discard".into(),
        };
        std::fs::write(r.repo.join("a.txt"), "one\ntwo\nthree\nfour\n").unwrap();
        let stale = r.svc.git_discard(discard(listed.clone())).await.unwrap();
        assert_eq!(stale.discarded, 0, "the file changed after the listing");
        assert_eq!(stale.skipped.len(), 1);
        assert_eq!(
            std::fs::read_to_string(r.repo.join("a.txt")).unwrap(),
            "one\ntwo\nthree\nfour\n"
        );
        let fresh = r
            .svc
            .git_status(&r.root())
            .await
            .unwrap()
            .into_iter()
            .find(|f| f.path == "a.txt")
            .unwrap()
            .blob;
        assert_ne!(fresh, listed);
        let done = r.svc.git_discard(discard(fresh)).await.unwrap();
        assert_eq!(done.discarded, 1);
        assert_eq!(
            std::fs::read_to_string(r.repo.join("a.txt")).unwrap(),
            "one\ntwo\n"
        );
    }
}
