//! Interactive rebase, driven without an editor: we generate the TODO
//! ourselves, write it to a scratch file inside the repo's private gitdir,
//! and hand git `GIT_SEQUENCE_EDITOR='mv -f <scratch>'` — git invokes the
//! editor as `$GIT_SEQUENCE_EDITOR <todo-path>`, so the move overwrites the
//! todo with our prepared content and removes the scratch to prove this
//! invocation's sequence-editor handoff ran. Content never crosses a
//! shell-quoting boundary (it travels via `write_git_path`), and the same
//! mechanism works locally, in tests, and over ssh.
//!
//! Once-off actions (squash/fixup/drop/reword/edit/move on a single commit,
//! amend-old-commit) compile into a generated todo over `<target>^..HEAD`.
//! While a rebase is paused (conflict/edit/break) the live todo at
//! `rebase-merge/git-rebase-todo` can be re-read and rewritten while holding
//! thegn's bounded advisory git-mutation lock. That excludes other thegn
//! writers only: git takes no lock on the todo, so an external editor or plain
//! `git rebase --edit-todo` can still race between the check and rename.

use super::{GitBackend, gpg_args, run_status, run_w};
use anyhow::{Context, Result, anyhow, bail};
use std::io::Read;
use std::time::Duration;
use thegn_core::git_operand as op;
use thegn_core::rebase_todo::{
    TodoAction, TodoEntry, parse_todo, place_fixup, retag, serialize_todo, todo_from_log,
};
use thegn_core::remote::GitLoc;
use thegn_core::util::sh_quote;

/// Per-process sequence for unique scratch names; the PID separates concurrent
/// Thegn processes and the counter separates concurrent operations in one.
static TODO_SCRATCH_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[cfg(test)]
type AmendRollbackHook = Option<Box<dyn FnMut(&GitLoc)>>;

#[cfg(test)]
thread_local! {
    static AMEND_ROLLBACK_HOOK: std::cell::RefCell<AmendRollbackHook> =
        std::cell::RefCell::new(None);
}

/// Read sequencer markers without conflating read failures with absence.
fn read_rebase_marker(loc: &GitLoc, rel: &str) -> Result<Option<Vec<u8>>> {
    loc.read_git_path_checked(rel)
        .with_context(|| format!("read sequencer marker {rel}"))
}

/// Markers that mean git's apply backend owns the sequencer: an apply-backend
/// `git rebase` writes `onto`/`rebasing`, `git am` writes `applying`.
const APPLY_BACKEND_MARKERS: [&str; 3] = [
    "rebase-apply/onto",
    "rebase-apply/rebasing",
    "rebase-apply/applying",
];
const PENDING_TODO_READ_LIMIT: usize = 16 * 1024 * 1024;

/// Resolve and read the local live todo without following a final-component
/// symlink. A missing path is distinct from an unreadable or non-regular one.
fn read_local_pending_todo(loc: &GitLoc) -> Result<Option<(std::path::PathBuf, Vec<u8>)>> {
    let GitLoc::Local(worktree) = loc else {
        bail!("local todo read requested for a non-local worktree");
    };
    let resolved = loc
        .git_text(&["rev-parse", "--git-path", "rebase-merge/git-rebase-todo"])
        .map_err(|e| anyhow!("cannot resolve live rebase todo path: {e}"))?;
    if resolved.is_empty() {
        bail!("cannot resolve live rebase todo path: git returned an empty path");
    }
    let path = if resolved.starts_with('/') {
        std::path::PathBuf::from(resolved)
    } else {
        worktree.join(resolved)
    };
    let bytes = read_local_pending_todo_for_path(&path)?;
    Ok(bytes.map(|bytes| (path, bytes)))
}

/// Atomically publish a local todo only while its exact previously-read bytes
/// are still present. The caller holds thegn's bounded advisory mutation lock,
/// excluding other thegn writers only; git takes no lock on this file, so an
/// external editor can still race between the check and rename.
fn replace_local_pending_todo(path: &std::path::Path, expected: &[u8], bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("live rebase todo has no parent directory"))?;
    let sequence = TODO_SCRATCH_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temporary = parent.join(format!(
        ".git-rebase-todo.thegn-{}-{sequence}",
        std::process::id()
    ));
    thegn_core::fsperm::write_owner_only_new(&temporary, bytes)
        .context("stage owner-only live rebase todo")?;
    let publish = (|| {
        let Some(current) = read_local_pending_todo_for_path(path)? else {
            bail!("rebase todo changed on disk — reload the editor before rewriting");
        };
        if current != expected {
            bail!("rebase todo changed on disk — reload the editor before rewriting");
        }
        thegn_core::fsperm::rename_replace(&temporary, path)
            .context("atomically replace live rebase todo")?;
        Ok(())
    })();
    if let Err(error) = publish {
        if let Err(cleanup_error) = std::fs::remove_file(&temporary)
            && cleanup_error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::debug!(target: "thegn::git", %cleanup_error, "could not remove staged live rebase todo");
        }
        return Err(error);
    }
    Ok(())
}

/// Re-read an already-resolved local todo path without following links.
pub(super) fn read_local_pending_todo_for_path(path: &std::path::Path) -> Result<Option<Vec<u8>>> {
    let file = match thegn_core::fsperm::open_regular_file_nofollow(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::symlink_metadata(path) {
                Ok(_) => {
                    return Err(error).context("open live rebase todo without following links");
                }
                Err(metadata_error) if metadata_error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(None);
                }
                Err(metadata_error) => {
                    return Err(metadata_error).context("inspect live rebase todo");
                }
            }
        }
        Err(error) => return Err(error).context("open live rebase todo without following links"),
    };
    let mut bytes = Vec::new();
    file.take(PENDING_TODO_READ_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .context("read live rebase todo")?;
    if bytes.len() > PENDING_TODO_READ_LIMIT {
        bail!("live rebase todo exceeds the {PENDING_TODO_READ_LIMIT}-byte read limit");
    }
    Ok(Some(bytes))
}

/// Run a read-only git probe without taking the mutation lock or advancing the
/// write epoch. A non-zero exit is an error for these observations.
fn run_read(loc: &GitLoc, args: &[&str]) -> Result<String> {
    let (status, stdout) = run_status(loc, args)?;
    if status != 0 {
        bail!("git {} failed with exit status {status}", args.join(" "));
    }
    Ok(stdout)
}

/// The commit id `HEAD` names right now. A rebase plan is verified against, and launched on, this one id.
fn head_oid(loc: &GitLoc) -> Result<String> {
    let out = run_read(loc, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let oid = out.trim();
    if oid.is_empty() {
        bail!("git returned no commit for HEAD");
    }
    Ok(oid.to_owned())
}

#[derive(Debug, Clone, Default)]
pub struct RebaseOpts {
    /// Disable gpg signing for the rewrite (`[git] override_gpg`).
    pub override_gpg: bool,
}

/// How a rebase invocation ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RebaseOutcome {
    /// Ran to completion.
    Done,
    /// Stopped on conflicting paths — resolve, then continue/skip/abort.
    Conflict,
    /// Stopped deliberately (an `edit`/`break` todo entry).
    Paused,
}

/// Why a paused rebase is paused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseReason {
    Conflict,
    Edit,
}

/// The live state of an in-progress interactive rebase, read from the
/// `rebase-merge/` gitdir files.
#[derive(Debug, Clone)]
pub struct RebaseStatus {
    /// What we are rebasing onto (sha).
    pub onto: String,
    /// The branch being rebased (e.g. `refs/heads/feat` shortened).
    pub head_name: String,
    /// The entry git stopped at (best effort).
    pub stopped_sha: Option<String>,
    /// Entries already executed.
    pub done: Vec<TodoEntry>,
    /// Entries still pending (rewritable while paused).
    pub remaining: Vec<TodoEntry>,
    pub paused: PauseReason,
}

/// The observed state of the interactive rebase sequencer.
#[derive(Debug, Clone)]
pub enum RebaseState {
    /// No interactive rebase markers are present.
    NotRunning,
    /// An interactive rebase is paused and its live state was read.
    Running(RebaseStatus),
    /// The sequencer could not be classified safely.
    Unknown(String),
}

/// Run `git rebase -i` with a prepared todo, classifying the exit.
fn rebase_with_todo(
    loc: &GitLoc,
    base: &str,
    todo: &[TodoEntry],
    opts: &RebaseOpts,
) -> Result<RebaseOutcome> {
    with_rebase_txn(loc, &["rebase", "-i"], super::MUTATION_LOCK_WAIT, || {
        rebase_with_todo_inner(loc, base, todo, opts)
    })
}

fn with_rebase_txn<T>(
    loc: &GitLoc,
    args: &[&str],
    wait: Duration,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let _txn = if !loc.is_remote() && crate::bridge::for_loc(loc).is_none() {
        super::begin_mutation_txn(loc, args, wait)?
    } else {
        None
    };
    f()
}

fn rebase_with_todo_inner(
    loc: &GitLoc,
    base: &str,
    todo: &[TodoEntry],
    opts: &RebaseOpts,
) -> Result<RebaseOutcome> {
    rebase_with_todo_pinned(loc, base, todo, opts, &mut || {})
}

/// `before_launch` runs after the todo scratch is written and before git is started. Production passes a no-op; tests use
/// it to move HEAD or start another rebase in exactly that window.
fn rebase_with_todo_pinned(
    loc: &GitLoc,
    base: &str,
    todo: &[TodoEntry],
    opts: &RebaseOpts,
    before_launch: &mut dyn FnMut(),
) -> Result<RebaseOutcome> {
    if loc.is_remote() || crate::bridge::for_loc(loc).is_some() {
        bail!(
            "interactive rebase requires a local stable sequence-editor handoff; this placement cannot pin the approved todo bytes, so nothing was changed"
        );
    }
    // git refuses a second rebase, but that non-zero exit would then be
    // classified from the OTHER rebase's markers and reported as this one's
    // pause or conflict; callers that amend and continue at "their" edit stop
    // would rewrite the commit the other rebase stopped at. Refuse up front.
    if has_rebase_state(loc).context("check for a rebase already in progress")? {
        bail!(
            "a rebase or sequencer is already in progress; finish or abort it before starting another history rewrite"
        );
    }
    if let Some(entry) = todo.iter().find(|entry| entry.action.is_commit())
        && matches!(
            &entry.action,
            TodoAction::Squash | TodoAction::Fixup | TodoAction::FixupC
        )
    {
        bail!(
            "cannot squash/fixup the first commit of the range: it has no previous commit — nothing was changed"
        );
    }
    // Guard the todo-build → rebase-apply window: `git rebase -i <base>` operates
    // on the CURRENT `base..HEAD`, but the todo was built from an earlier snapshot
    // (possibly under a separate lock). If a commit landed on the branch in
    // between, it is in `base..HEAD` yet absent from the todo, and git rebase
    // silently DROPS any in-range commit without a todo line — losing history.
    // Every planned commit (including `drop`ped ones, which keep a `drop <sha>`
    // line) is in the todo, so a range commit missing from it means HEAD advanced.
    // Bail loudly rather than rewrite the branch to a lossy result.
    let pinned_head = head_oid(loc).context("verify rebase range before starting")?;
    {
        let range = if base == "--root" {
            pinned_head.clone()
        } else {
            format!("{base}..{pinned_head}")
        };
        let revs = run_read(loc, &["rev-list", "--reverse", &range])
            .context("verify rebase range before starting")?;
        let expected = revs
            .split_whitespace()
            .map(|oid| canonical_commit_id(oid, "rebase range"))
            .collect::<Result<Vec<_>>>()?;
        let merges = run_read(loc, &["rev-list", "--merges", &range])
            .context("verify rebase range has no merges")?;
        if !merges.trim().is_empty() {
            bail!("range contains merge commits — rebase them manually");
        }
        // Panel-built todos carry abbreviated ids. Compare canonical commit ids
        // and ignore structural/no-op actions that have no commit identity.
        let expected_set: std::collections::HashSet<_> =
            expected.iter().map(String::as_str).collect();
        let planned =
            planned_commit_ids(todo, pinned_head.len(), &expected_set, &mut |expressions| {
                let mut args = vec!["rev-parse"];
                args.extend(expressions.iter().map(String::as_str));
                run_read(loc, &args)
            })?;
        let planned_set: std::collections::HashSet<_> =
            planned.iter().map(String::as_str).collect();
        if expected_set != planned_set
            || expected_set.len() != expected.len()
            || planned_set.len() != planned.len()
        {
            bail!("branch advanced or todo does not exactly cover the range — reload and retry");
        }
    }
    let scratch_name = format!(
        "thegn-todo-{}-{}",
        std::process::id(),
        TODO_SCRATCH_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let mut cleanup_path = None;
    let result = (|| {
        let scratch = loc
            .git_text(&["rev-parse", "--git-path", &scratch_name])
            .map_err(|e| anyhow!("cannot resolve todo scratch path: {e}"))?;
        if scratch.is_empty() {
            bail!("cannot resolve todo scratch path: git returned an empty path");
        }
        let scratch = if scratch.starts_with('/') {
            scratch
        } else {
            format!("{}/{scratch}", loc.path())
        };
        match loc {
            GitLoc::Local(_) => {
                thegn_core::fsperm::write_owner_only_new(
                    std::path::Path::new(&scratch),
                    serialize_todo(todo).as_bytes(),
                )
                .context("create owner-only rebase todo scratch file")?;
                cleanup_path = Some(scratch.clone());
            }
            _ => {
                cleanup_path = Some(scratch.clone());
                if let Err(error) =
                    loc.write_git_path_new(&scratch_name, serialize_todo(todo).as_bytes())
                {
                    if error.kind() == std::io::ErrorKind::AlreadyExists {
                        cleanup_path = None;
                    }
                    tracing::debug!(target: "thegn::git", %error, "could not write prepared rebase todo scratch file");
                    return Err(error).context("write prepared rebase todo");
                }
            }
        }
        before_launch();
        let head_now = head_oid(loc).context("re-check HEAD before starting the rebase")?;
        if head_now != pinned_head {
            bail!(
                "HEAD moved from {} to {} after the rebase plan was verified — reload and retry; nothing was changed",
                pinned_head.get(..12).unwrap_or(&pinned_head),
                head_now.get(..12).unwrap_or(&head_now)
            );
        }
        if has_rebase_state(loc).context("check for a rebase already in progress")? {
            bail!(
                "a rebase or sequencer is already in progress; finish or abort it before starting another history rewrite"
            );
        }
        // The move removes the unique scratch file. If git refuses the rebase
        // without invoking our sequence editor (another rebase started in the
        // window above), the scratch remains and no foreign state is accepted.
        let editor = format!("mv -f {}", sh_quote(&scratch));
        let mut args = gpg_args(opts.override_gpg).to_vec();
        args.extend([
            "rebase",
            "-i",
            "--no-autosquash",
            "--empty=keep", // default --empty=stop would pause on empty commits
            base,
        ]);
        let envs = [
            ("GIT_SEQUENCE_EDITOR", editor.as_str()),
            ("GIT_EDITOR", ":"),
        ];
        let run = run_w(loc, &envs, &args);
        let handoff_ran = match std::fs::symlink_metadata(&scratch) {
            Ok(_) => false,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) => return Err(error).context("probe rebase todo handoff"),
        };
        if !handoff_ran {
            if has_rebase_state(loc)
                .context("check for a rebase already in progress before classifying")?
            {
                bail!(
                    "a rebase or sequencer is already in progress; finish or abort it before starting another history rewrite"
                );
            }
            let outcome = classify(loc, run)?;
            if outcome != RebaseOutcome::Done {
                bail!(
                    "a rebase or sequencer is already in progress; finish or abort it before starting another history rewrite"
                );
            }
            return Ok(outcome);
        }
        classify(loc, run)
    })();
    match cleanup_path {
        Some(path) if matches!(loc, GitLoc::Local(_)) => match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(target: "thegn::git", %error, "could not remove prepared rebase todo scratch file")
            }
        },
        Some(path) => match loc
            .sh_command(&format!("rm -f -- {}", sh_quote(&path)))
            .status()
        {
            Ok(status) if status.success() => {}
            Ok(_) => {
                tracing::warn!(target: "thegn::git", "could not remove prepared rebase todo scratch file")
            }
            Err(error) => {
                tracing::warn!(target: "thegn::git", %error, "could not remove prepared rebase todo scratch file")
            }
        },
        None => {
            tracing::debug!(target: "thegn::git", "prepared rebase todo scratch file was not created; no cleanup needed")
        }
    }
    result
}

/// Expressions passed to one `git rev-parse` process at most. Keeps a long
/// todo to a handful of spawns.
const PLANNED_ID_BATCH: usize = 512;

/// Maximum total `<sha>^{commit}` expression bytes (including one separator
/// per expression) passed to one `git rev-parse` process. Well below the
/// Windows 32,767-character command-line limit once the executable, fixed
/// options and worktree path are added. A longer expression goes alone.
const PLANNED_ID_ARG_BUDGET: usize = 8 * 1024;

/// Canonical commit ids of the todo's commit entries, in no particular order.
///
/// An entry that already carries a canonical full object id (`full_len` hex
/// digits, the repository's id length) present in `expected` needs no git
/// process: the caller's range comparison proves it names a commit of the
/// range. Every other entry is resolved through `resolve` so abbreviated and
/// full tag/peeled ids keep their commit-ish semantics. One
/// `<sha>^{commit}` expression per entry, batched by count and total argument
/// bytes, must answer one id per line. Spawning one `rev-parse` per entry
/// made a long plan cost a process per commit.
fn planned_commit_ids(
    todo: &[TodoEntry],
    full_len: usize,
    expected: &std::collections::HashSet<&str>,
    resolve: &mut dyn FnMut(&[String]) -> Result<String>,
) -> Result<Vec<String>> {
    let mut planned = Vec::new();
    let mut abbreviated = Vec::new();
    for entry in todo.iter().filter(|entry| entry.action.is_commit()) {
        if entry.sha.starts_with('-') {
            // Never let a todo id reach git as an option.
            bail!("planned todo entry {:?} is not a commit id", entry.sha);
        }
        if entry.sha.len() == full_len && entry.sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            let canonical = entry.sha.to_ascii_lowercase();
            if expected.contains(canonical.as_str()) {
                planned.push(canonical);
                continue;
            }
        }
        abbreviated.push(format!("{}^{{commit}}", entry.sha));
    }
    let mut start = 0;
    while start < abbreviated.len() {
        let mut end = start;
        let mut bytes = 0usize;
        while end < abbreviated.len() && end - start < PLANNED_ID_BATCH {
            let next = abbreviated[end].len() + 1;
            if end > start && bytes + next > PLANNED_ID_ARG_BUDGET {
                break;
            }
            bytes += next;
            end += 1;
        }
        let batch = &abbreviated[start..end];
        let out = resolve(batch)?;
        let before = planned.len();
        for oid in out.lines() {
            planned.push(canonical_commit_id(oid.trim(), "planned todo")?);
        }
        if planned.len() - before != batch.len() {
            bail!("git did not resolve every planned todo entry to one commit");
        }
        start = end;
    }
    Ok(planned)
}

fn canonical_commit_id(value: &str, source: &str) -> Result<String> {
    if !matches!(value.len(), 40 | 64) || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("git returned a malformed canonical object id for {source}");
    }
    Ok(value.to_ascii_lowercase())
}

/// Map a rebase invocation result onto Done/Conflict/Paused by probing the
/// repo. Both exit statuses need the probe: `edit`/`break` stops exit ZERO
/// (a zero exit with `rebase-merge/` still present is a pause, not
/// completion), while conflicts exit non-zero; a non-zero exit with no
/// rebase in progress is a real error.
fn classify(loc: &GitLoc, res: Result<String>) -> Result<RebaseOutcome> {
    let merge_backend = read_rebase_marker(loc, "rebase-merge/onto")
        .map_err(uncertain_rebase)?
        .is_some();
    for marker in APPLY_BACKEND_MARKERS {
        if read_rebase_marker(loc, marker)
            .map_err(uncertain_rebase)?
            .is_some()
        {
            bail!(
                "cannot classify interactive rebase with {marker}; inspect the Git state and \
                 recover manually"
            );
        }
    }
    match res {
        Ok(_) if !merge_backend => Ok(RebaseOutcome::Done),
        Ok(_) => {
            verify_interactive_pause(loc, false).map_err(uncertain_rebase)?;
            Ok(RebaseOutcome::Paused)
        }
        Err(e) => {
            if !merge_backend {
                return Err(e);
            }
            verify_interactive_pause(loc, false).map_err(uncertain_rebase)?;
            // This is only a presence probe; `-z` makes any path bytes safe to
            // frame, and even a lossy display conversion remains nonempty.
            let conflicts = run_read(loc, &["diff", "--name-only", "-z", "--diff-filter=U"])
                .context("probe unmerged paths while classifying rebase")
                .map_err(uncertain_rebase)?;
            if !conflicts.is_empty() {
                Ok(RebaseOutcome::Conflict)
            } else {
                verify_interactive_pause(loc, true).map_err(uncertain_rebase)?;
                Ok(RebaseOutcome::Paused)
            }
        }
    }
}

fn uncertain_rebase(error: impl std::fmt::Display) -> anyhow::Error {
    anyhow!(
        "interactive rebase state is uncertain ({error}); inspect the repository and use git \
         rebase --continue, --skip, or --abort manually only after confirming its state"
    )
}

fn verify_interactive_pause(loc: &GitLoc, require_stopped_sha: bool) -> Result<()> {
    for marker in [
        "rebase-merge/onto",
        "rebase-merge/head-name",
        "rebase-merge/done",
        "rebase-merge/git-rebase-todo",
    ] {
        let bytes = read_rebase_marker(loc, marker)?
            .ok_or_else(|| anyhow!("required marker {marker} is absent"))?;
        std::str::from_utf8(&bytes)
            .with_context(|| format!("required marker {marker} is malformed"))?;
    }
    if require_stopped_sha {
        let stopped_sha = read_rebase_marker(loc, "rebase-merge/stopped-sha")?
            .ok_or_else(|| anyhow!("no stopped-sha proves an edit or break stop"))?;
        let stopped_sha = std::str::from_utf8(&stopped_sha)
            .context("stopped-sha marker is malformed")?
            .trim();
        canonical_commit_id(stopped_sha, "stopped-sha")?;
    }
    Ok(())
}

/// The base argument for rewriting history that includes `sha`: its parent,
/// or `--root` only when both the commit graph and commit object prove it is a
/// root. Shallow boundaries look parentless to `rev-list` but retain parent
/// headers in the commit object, so they must be refused.
fn base_for(loc: &GitLoc, sha: &str) -> Result<String> {
    let commit_expr = format!("{sha}^{{commit}}");
    let commit = run_read(loc, &["rev-parse", "--verify", "-q", &commit_expr])
        .with_context(|| format!("verify rebase target {sha}"))?;
    // `run_read` returns stdout verbatim, including rev-parse's trailing
    // newline. Pass the object id as one clean argument to rev-list.
    let commit = commit.trim();
    let parents = run_read(loc, &["rev-list", "--parents", "-n", "1", commit])
        .with_context(|| format!("read parents of rebase target {sha}"))?;
    let mut ids = parents.split_whitespace();
    let _verified_commit = ids
        .next()
        .ok_or_else(|| anyhow!("git returned no commit for {sha}"))?;
    match (ids.next(), ids.next()) {
        (Some(parent), None) => Ok(parent.to_owned()),
        (None, None) => {
            let object = run_read(loc, &["cat-file", "commit", commit])
                .with_context(|| format!("read commit object of rebase target {sha}"))?;
            let has_parent = object
                .lines()
                .take_while(|line| !line.is_empty())
                .any(|line| line.starts_with("parent "));
            if has_parent {
                bail!(
                    "{sha} is a shallow-clone boundary: git has no local history behind it, so it cannot be rebased as a root commit; fetch more history first (for example `git fetch --deepen=1`); nothing was changed"
                );
            }
            Ok("--root".to_string())
        }
        _ => bail!("merge commits cannot be rebased here"),
    }
}

/// Generate the pick-everything todo for `base..HEAD` (oldest first).
fn todo_for(loc: &GitLoc, base: &str) -> Result<Vec<TodoEntry>> {
    let range = if base == "--root" {
        "HEAD".to_string()
    } else {
        format!("{base}..HEAD")
    };
    let out = run_read(loc, &todo_log_args(&range, !loc.is_remote()))?;
    let todo = todo_from_log(&out)?;
    if todo.is_empty() {
        bail!("no commits to rebase");
    }
    // Merge commits cannot be linearized by a plain rebase -i; refuse with a
    // clear error instead of silently dropping them (no --rebase-merges yet).
    let merges = run_read(loc, &["log", "--merges", "--format=%h", &range])?;
    if !merges.trim().is_empty() {
        bail!("range contains merge commits — rebase them manually");
    }
    Ok(todo)
}

fn todo_log_args(range: &str, local: bool) -> Vec<&str> {
    let mut args = vec!["log", "--reverse"];
    if local {
        args.extend(["--no-show-signature", "--color=never"]);
    }
    args.extend(["--format=%x1f%H%x1f%s", range]);
    args
}

pub trait RebaseOps: GitBackend {
    /// The pick-everything todo for `<sha>^..HEAD` — the seed the
    /// interactive-rebase view edits before `rebase_interactive`.
    fn rebase_todo_for(&self, loc: &GitLoc, oldest_sha: &str) -> Result<Vec<TodoEntry>> {
        op::revision(oldest_sha)?;
        todo_for(loc, &base_for(loc, oldest_sha)?)
    }

    /// Build the interactive TODO for commits after an explicitly marked base.
    /// Unlike `rebase_todo_for`, the base may be any ancestor, not only the
    /// parent of the oldest selected commit.
    fn rebase_todo_since(&self, loc: &GitLoc, base_sha: &str) -> Result<Vec<TodoEntry>> {
        op::revision(base_sha)?;
        let base = run_read(
            loc,
            &["rev-parse", "--verify", &format!("{base_sha}^{{commit}}")],
        )
        .with_context(|| "marked base no longer exists; press B to re-mark")?;
        let head = run_read(loc, &["rev-parse", "--verify", "HEAD^{commit}"])?;
        if base.trim() == head.trim() {
            bail!("marked base is HEAD: no commits to rebase");
        }
        let (status, merge_base) = run_status(loc, &["merge-base", base.trim(), "HEAD"])?;
        if status == 1 {
            bail!("marked base is not an ancestor of HEAD; press B to re-mark");
        }
        if status != 0 {
            bail!("git merge-base failed with exit status {status}");
        }
        if merge_base.trim() != base.trim() {
            bail!("marked base is not an ancestor of HEAD; press B to re-mark");
        }
        todo_for(loc, base.trim())
    }

    /// Run an interactive rebase of `<base>..HEAD` with a caller-edited todo.
    fn rebase_interactive(
        &self,
        loc: &GitLoc,
        base: &str,
        todo: &[TodoEntry],
        opts: &RebaseOpts,
    ) -> Result<RebaseOutcome> {
        rebase_with_todo(loc, base, todo, opts)
    }

    /// Once-off: retag `targets` (squash/fixup/drop/edit) and rebase. For
    /// squash/fixup, the range includes the commit the oldest target folds
    /// into; when `oldest_sha` is itself a target, the range starts at its
    /// parent's parent.
    fn rebase_retag(
        &self,
        loc: &GitLoc,
        oldest_sha: &str,
        targets: &[&str],
        action: TodoAction,
        opts: &RebaseOpts,
    ) -> Result<RebaseOutcome> {
        rebase_retag_within(
            loc,
            oldest_sha,
            targets,
            action,
            opts,
            super::MUTATION_LOCK_WAIT,
        )
    }

    /// Once-off: move `sha` one position up (older) or down (newer).
    fn rebase_move(
        &self,
        loc: &GitLoc,
        sha: &str,
        up: bool,
        opts: &RebaseOpts,
    ) -> Result<RebaseOutcome> {
        with_rebase_txn(loc, &["rebase", "-i"], super::MUTATION_LOCK_WAIT, || {
            // Span one commit further back than the target so an upward move has
            // somewhere to go.
            let parent = base_for(loc, sha)?;
            let base = if parent == "--root" {
                parent
            } else {
                base_for(loc, &parent)?
            };
            let todo = todo_for(loc, &base)?;
            let todo = thegn_core::rebase_todo::move_entry(&todo, sha, up)?;
            rebase_with_todo(loc, &base, &todo, opts)
        })
    }

    /// Reword a commit. HEAD rewords amend in place; older commits stop at
    /// the target with `edit`, amend `--only` (so currently-staged changes
    /// are NOT swept into the commit), and continue. git refuses to start a
    /// rebase while the index has uncommitted changes, so staged changes are
    /// parked in a staged-only stash for the duration and restored — still
    /// staged — via `stash pop --index`.
    fn reword(&self, loc: &GitLoc, sha: &str, message: &str, opts: &RebaseOpts) -> Result<()> {
        reword_within(self, loc, sha, message, opts, super::MUTATION_LOCK_WAIT)
    }

    /// Change a commit's author identity and/or author timestamp while keeping
    /// its message and tree. An older target is edited by its exact object id;
    /// staged changes are parked and restored as staged around the rebase.
    fn amend_author_date(
        &self,
        loc: &GitLoc,
        sha: &str,
        identity: Option<&str>,
        date: Option<&str>,
        opts: &RebaseOpts,
    ) -> Result<()> {
        amend_author_date_within(
            self,
            loc,
            sha,
            identity,
            date,
            opts,
            super::MUTATION_LOCK_WAIT,
        )
    }

    /// Amend an old commit with the currently staged changes: a fixup commit
    /// placed (by sha, immune to subject collisions) directly after its
    /// target, then an autosquash-style rebase.
    fn amend_old_commit(
        &self,
        loc: &GitLoc,
        target: &str,
        opts: &RebaseOpts,
    ) -> Result<RebaseOutcome> {
        with_rebase_txn(
            loc,
            &["commit", "--fixup"],
            super::MUTATION_LOCK_WAIT,
            || {
                if !index_has_staged_changes(loc)? {
                    bail!("nothing staged to amend into the commit");
                }
                for marker in ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD"] {
                    if loc.read_git_path_checked(marker)?.is_some() {
                        bail!(
                            "cannot amend an old commit while {marker} exists (another Git operation owns the index); finish or abort it first; nothing was changed"
                        );
                    }
                }
                let before = head_oid(loc).context("read HEAD before the fixup commit")?;
                let branch = loc
                    .git_text(&["symbolic-ref", "--quiet", "HEAD"])
                    .map_err(|e| {
                        anyhow!("cannot identify the current branch before the fixup commit: {e}")
                    })?
                    .trim()
                    .to_owned();
                let mut args = gpg_args(opts.override_gpg).to_vec();
                let fixup = format!("--fixup={target}");
                args.extend(["commit", "--no-verify", &fixup]);
                run_w(loc, &[], &args)?;
                let fixup_sha = head_oid(loc).context("read HEAD after the fixup commit")?;
                let identity = loc.git_text(&["show", "-s", "--format=%P%x00%s", &fixup_sha])?;
                let mut fields = identity.trim_end().split('\0');
                let parent = fields.next().unwrap_or_default();
                let subject = fields.next().unwrap_or_default();
                if parent != before || !subject.starts_with("fixup! ") {
                    bail!(
                        "HEAD moved while creating the fixup commit; refusing to amend from an unverified commit"
                    );
                }
                let res = (|| {
                    let base = base_for(loc, target)?;
                    let todo = todo_for(loc, &base)?;
                    let todo = place_fixup(&todo, &fixup_sha, target)?;
                    rebase_with_todo(loc, &base, &todo, opts)
                })();
                // A rebase that never started (unstaged changes, merges in the
                // range, a target that is not an ancestor, …) must not strand
                // the `fixup!` commit on HEAD while reporting failure: undo it
                // so the changes are staged again, exactly as before.
                if let Err(error) = res {
                    let rebase_started = read_rebase_marker(loc, "rebase-merge/onto")
                        .map(|m| m.is_some())
                        .unwrap_or(true);
                    if rebase_started {
                        return Err(error);
                    }
                    #[cfg(test)]
                    AMEND_ROLLBACK_HOOK.with(|hook| {
                        if let Some(hook) = hook.borrow_mut().as_mut() {
                            hook(loc);
                        }
                    });
                    return match run_w(loc, &[], &["update-ref", &branch, &before, &fixup_sha]) {
                        Ok(_) => Err(error.context(
                            "amend into the old commit did not start; the fixup commit was undone and the changes are staged again",
                        )),
                        Err(undo) => Err(error.context(format!(
                            "amend into the old commit did not start; could not safely undo fixup commit {fixup_sha}, so branch state was left untouched ({undo:#})"
                        ))),
                    };
                }
                res
            },
        )
    }

    /// Rebase the current branch onto `target`, replaying only the commits
    /// after `marked_base` (`git rebase --onto`). `marked_base` is the
    /// lazygit "mark base commit" — typically the last commit shared with
    /// the old parent branch.
    fn rebase_onto(
        &self,
        loc: &GitLoc,
        target: &str,
        marked_base: &str,
        opts: &RebaseOpts,
    ) -> Result<RebaseOutcome> {
        op::revision(target)?;
        op::revision(marked_base)?;
        let mut args = gpg_args(opts.override_gpg).to_vec();
        args.extend(["rebase", "--onto", target, marked_base]);
        classify(loc, run_w(loc, &[("GIT_EDITOR", ":")], &args))
    }

    /// Plain `git rebase <branch>` of the current branch.
    fn rebase_branch(
        &self,
        loc: &GitLoc,
        branch: &str,
        opts: &RebaseOpts,
    ) -> Result<RebaseOutcome> {
        let branch = op::revision(branch)?;
        let mut args = gpg_args(opts.override_gpg).to_vec();
        args.extend(["rebase", "--", branch]);
        classify(loc, run_w(loc, &[("GIT_EDITOR", ":")], &args))
    }

    /// Continue a paused rebase. A patch that `move_patch_to_index` parked
    /// for this rebase lands in the index once it completes.
    fn rebase_continue(&self, loc: &GitLoc) -> Result<RebaseOutcome> {
        super::patch::with_mutation_txn(loc, &["rebase", "--continue"], || {
            let pending = super::patch::read_pending_patch(loc)?;
            let outcome = classify(
                loc,
                run_w(loc, &[("GIT_EDITOR", ":")], &["rebase", "--continue"]),
            )?;
            super::patch::finish_pending_patch(loc, pending, outcome)
        })
    }

    /// Skip the stopped commit; like [`RebaseOps::rebase_continue`], a parked
    /// moved patch lands in the index once the rebase completes.
    fn rebase_skip(&self, loc: &GitLoc) -> Result<RebaseOutcome> {
        super::patch::with_mutation_txn(loc, &["rebase", "--skip"], || {
            let pending = super::patch::read_pending_patch(loc)?;
            let outcome = classify(
                loc,
                run_w(loc, &[("GIT_EDITOR", ":")], &["rebase", "--skip"]),
            )?;
            super::patch::finish_pending_patch(loc, pending, outcome)
        })
    }

    fn rebase_abort(&self, loc: &GitLoc) -> Result<()> {
        run_w(loc, &[], &["rebase", "--abort"]).map(|_| ())
    }

    /// The paused rebase's live state, or `NotRunning` when no sequencer state
    /// is present. An unreadable sequencer is `Unknown`, never absence.
    /// Apply-backend rebase and `git am` state is an error.
    fn rebase_status(&self, loc: &GitLoc) -> Result<RebaseState> {
        let onto = match read_rebase_marker(loc, "rebase-merge/onto") {
            Ok(onto) => onto,
            Err(error) => return Ok(RebaseState::Unknown(format!("{error:#}"))),
        };
        let Some(onto) = onto else {
            for marker in APPLY_BACKEND_MARKERS {
                let present = match read_rebase_marker(loc, marker) {
                    Ok(present) => present,
                    Err(error) => return Ok(RebaseState::Unknown(format!("{error:#}"))),
                };
                if present.is_some() {
                    return Err(anyhow!(
                        "a rebase that is not an interactive thegn rebase, or a git am, is in progress ({marker} exists); finish or abort it with git (git rebase --continue/--abort or git am --continue/--abort) before using the rebase editor"
                    ));
                }
            }
            return Ok(RebaseState::NotRunning);
        };
        let Some(head_name) = (match read_rebase_marker(loc, "rebase-merge/head-name") {
            Ok(head_name) => head_name,
            Err(error) => return Ok(RebaseState::Unknown(format!("{error:#}"))),
        }) else {
            return Ok(RebaseState::Unknown(
                "rebase state is unreadable: missing head-name".into(),
            ));
        };
        let Some(remaining) = (match read_rebase_marker(loc, "rebase-merge/git-rebase-todo") {
            Ok(remaining) => remaining,
            Err(error) => return Ok(RebaseState::Unknown(format!("{error:#}"))),
        }) else {
            return Ok(RebaseState::Unknown(
                "rebase state is unreadable: missing pending todo".into(),
            ));
        };
        let done = match read_rebase_marker(loc, "rebase-merge/done") {
            Ok(done) => done.unwrap_or_default(),
            Err(error) => return Ok(RebaseState::Unknown(format!("{error:#}"))),
        };
        let text = |b: Option<Vec<u8>>| {
            b.map(|b| String::from_utf8_lossy(&b).trim().to_string())
                .unwrap_or_default()
        };
        // Only presence is consumed here. NUL framing means a newline or other
        // delimiter in a path cannot be mistaken for a record boundary.
        let conflicts = match run_read(loc, &["diff", "--name-only", "-z", "--diff-filter=U"])
            .context("probe unmerged paths in rebase status")
        {
            Ok(conflicts) => conflicts,
            Err(error) => return Ok(RebaseState::Unknown(format!("{error:#}"))),
        };
        let conflicted = !conflicts.is_empty();
        let stopped_sha = match read_rebase_marker(loc, "rebase-merge/stopped-sha") {
            Ok(stopped_sha) => stopped_sha,
            Err(error) => return Ok(RebaseState::Unknown(format!("{error:#}"))),
        };
        Ok(RebaseState::Running(RebaseStatus {
            onto: text(Some(onto)),
            head_name: {
                let head_name = text(Some(head_name));
                head_name
                    .strip_prefix("refs/heads/")
                    .map(str::to_owned)
                    .unwrap_or(head_name)
            },
            stopped_sha: stopped_sha
                .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_string())
                .filter(|sha| !sha.is_empty()),
            done: parse_todo(&text(Some(done))),
            remaining: parse_todo(&text(Some(remaining))),
            paused: if conflicted {
                PauseReason::Conflict
            } else {
                PauseReason::Edit
            },
        }))
    }

    /// Rewrite the PENDING entries of a paused rebase (reorder/drop/retag
    /// mid-flight). The bounded advisory mutation lock excludes other thegn
    /// writers only; git takes no lock on this file, so an external editor can
    /// still race between the exact-byte check and atomic rename.
    fn rewrite_pending_todo(&self, loc: &GitLoc, todo: &[TodoEntry]) -> Result<()> {
        rewrite_live_todo_within(loc, todo, None, super::MUTATION_LOCK_WAIT)
    }

    /// [`rewrite_pending_todo`](Self::rewrite_pending_todo) with a
    /// lost-update guard: `baseline` is the pending list AS THE EDITOR READ
    /// IT, and the write is refused when the on-disk todo bytes differ from
    /// the bytes read before parsing. Local and remote writes both make an
    /// exact-byte final check under the bounded advisory mutation lock. The
    /// lock excludes other thegn writers only; git takes no lock on the todo,
    /// so an external editor can still race between check and rename.
    fn rewrite_pending_todo_checked(
        &self,
        loc: &GitLoc,
        todo: &[TodoEntry],
        baseline: &[TodoEntry],
    ) -> Result<()> {
        rewrite_live_todo_within(loc, todo, Some(baseline), super::MUTATION_LOCK_WAIT)
    }
}

fn rebase_retag_within(
    loc: &GitLoc,
    oldest_sha: &str,
    targets: &[&str],
    action: TodoAction,
    opts: &RebaseOpts,
    wait: Duration,
) -> Result<RebaseOutcome> {
    with_rebase_txn(loc, &["rebase", "-i"], wait, || {
        let is_fold = matches!(
            &action,
            TodoAction::Squash | TodoAction::Fixup | TodoAction::FixupC
        );
        let is_target = if is_fold {
            let oldest_id = run_read(
                loc,
                &["rev-parse", "--verify", &format!("{oldest_sha}^{{commit}}")],
            )?;
            let mut found = false;
            for target in targets {
                let target_id = run_read(
                    loc,
                    &["rev-parse", "--verify", &format!("{target}^{{commit}}")],
                )?;
                if target_id.trim() == oldest_id.trim() {
                    found = true;
                    break;
                }
            }
            found
        } else {
            false
        };
        let base = if is_target {
            let parent = base_for(loc, oldest_sha)?;
            if parent == "--root" {
                bail!("cannot squash/fixup the root commit: it has no previous commit");
            }
            base_for(loc, &parent)?
        } else {
            base_for(loc, oldest_sha)?
        };
        let todo = todo_for(loc, &base)?;
        let todo = retag(&todo, targets, action)?;
        rebase_with_todo(loc, &base, &todo, opts)
    })
}

fn reword_within<T: RebaseOps + ?Sized>(
    backend: &T,
    loc: &GitLoc,
    sha: &str,
    message: &str,
    opts: &RebaseOpts,
    wait: Duration,
) -> Result<()> {
    with_rebase_txn(loc, &["rebase", "-i"], wait, || {
        op::revision(sha)?;
        let head = loc
            .git_text(&["rev-parse", "HEAD"])
            .map_err(|e| anyhow!("no HEAD: {e}"))?;
        // Compare full object ids: a symbolic or abbreviated revision
        // (`HEAD`, `main~0`, a short sha) must still be recognised as HEAD,
        // and the rebase path below addresses the commit by its full id.
        let commit_expr = format!("{sha}^{{commit}}");
        let target = loc
            .git_text(&["rev-parse", "--verify", "-q", &commit_expr])
            .map_err(|e| anyhow!("resolve reword target {sha}: {e}"))?;
        let sha = target.trim();
        let is_head = sha == head.trim();
        let amend = |loc: &GitLoc| -> Result<()> {
            let mut args = gpg_args(opts.override_gpg).to_vec();
            args.extend([
                "commit",
                "--amend",
                "--only",
                "--allow-empty",
                "--no-verify",
                "-m",
                message,
            ]);
            run_w(loc, &[], &args).map(|_| ())
        };
        if is_head {
            return amend(loc);
        }
        let staged = index_has_staged_changes(loc)?;
        if staged {
            let args = ["stash", "push", "--staged", "--quiet", "-m", "thegn reword"];
            run_w(loc, &[], &args).context("park staged changes for the reword rebase")?;
        }
        let rewrite = || -> Result<()> {
            let base = base_for(loc, sha)?;
            let todo = todo_for(loc, &base)?;
            let todo = retag(&todo, &[sha], TodoAction::Edit)?;
            match rebase_with_todo(loc, &base, &todo, opts)? {
                RebaseOutcome::Paused => {}
                RebaseOutcome::Conflict => bail!("rebase hit a conflict before the reword stop"),
                RebaseOutcome::Done => bail!("rebase did not stop at the commit to reword"),
            }
            amend(loc)?;
            match backend.rebase_continue(loc)? {
                RebaseOutcome::Done => Ok(()),
                RebaseOutcome::Conflict => {
                    bail!("conflict while replaying commits after the reword")
                }
                RebaseOutcome::Paused => bail!("rebase paused unexpectedly after the reword"),
            }
        };
        let res = rewrite();
        if staged {
            // On the error path the rebase may still be paused (e.g. the
            // amend failed at the `edit` stop). Popping into that state would
            // drop the stash and leave the changes where `rebase --abort`'s
            // hard reset destroys them, so keep them parked instead.
            let rebase_running = read_rebase_marker(loc, "rebase-merge/onto")
                .and_then(|merge| {
                    if merge.is_some() {
                        Ok(true)
                    } else {
                        APPLY_BACKEND_MARKERS
                            .iter()
                            .try_fold(false, |active, marker| {
                                Ok::<bool, anyhow::Error>(
                                    active || read_rebase_marker(loc, marker)?.is_some(),
                                )
                            })
                    }
                })
                .unwrap_or(true);
            if res.is_err() && rebase_running {
                return res.context(
                    "your staged changes are parked in the stash \"thegn reword\"; finish or abort the rebase, then pop it",
                );
            }
            // Best-effort on the error path (a conflicted worktree cannot
            // take the pop); the stash stays recoverable either way.
            let pop = run_w(loc, &[], &["stash", "pop", "--index", "--quiet"]);
            if res.is_ok() {
                pop.context("restore parked staged changes after the reword")?;
            }
        }
        res
    })
}

/// Whether the index differs from HEAD. `git diff --cached --quiet` exits 1
/// for staged changes and 0 for none; anything else (a spawn failure, a
/// corrupt index, a signal) is an error, never a guess either way.
fn index_has_staged_changes(loc: &GitLoc) -> Result<bool> {
    let (status, _) = run_status(loc, &["diff", "--cached", "--quiet"])
        .context("check whether anything is staged")?;
    staged_from_diff_status(status)
}

fn staged_from_diff_status(status: i32) -> Result<bool> {
    match status {
        0 => Ok(false),
        1 => Ok(true),
        other => {
            bail!("could not tell whether anything is staged (git diff --cached exited {other})")
        }
    }
}

/// Validate optional author fields before a history rewrite is admitted.
pub fn validate_author_metadata(identity: Option<&str>, date: Option<&str>) -> Result<()> {
    parse_author_metadata(identity, date).map(|_| ())
}

fn parse_author_metadata(
    identity: Option<&str>,
    date: Option<&str>,
) -> Result<(Option<String>, Option<String>, Option<String>)> {
    let (name, email) = match identity {
        Some(identity) => {
            let Some((name, email)) = identity
                .trim()
                .strip_suffix('>')
                .and_then(|value| value.rsplit_once(" <"))
            else {
                bail!("author must use Name <email> format");
            };
            let (name, email) = (name.trim(), email.trim());
            let has_control =
                |value: &str| value.chars().any(|ch| matches!(ch, '\n' | '\r' | '\0'));
            if name.is_empty()
                || email.is_empty()
                || email.contains('<')
                || email.contains('>')
                || has_control(name)
                || has_control(email)
            {
                bail!("author must use a non-empty Name <email> identity");
            }
            (Some(name.to_owned()), Some(email.to_owned()))
        }
        None => (None, None),
    };
    let normalized_date = match date {
        Some(date) => {
            let parsed = chrono::DateTime::parse_from_rfc3339(date.trim()).map_err(|_| {
                anyhow!("author date must be RFC3339, for example 2025-04-03T12:30:00Z")
            })?;
            if parsed.timestamp() < 0 {
                bail!("author date must not be before the Unix epoch");
            }
            // The leading `@` marks git's raw `<seconds> <zone>` form. A bare
            // number is only read as a Unix timestamp when it has nine or more
            // digits, so earlier dates would silently become "now". Fractional
            // RFC3339 seconds normalize to the whole second; the offset is
            // preserved.
            Some(parsed.format("@%s %z").to_string())
        }
        None => None,
    };
    if name.is_none() && normalized_date.is_none() {
        bail!("enter an author identity or timestamp");
    }
    Ok((name, email, normalized_date))
}

fn amend_author_date_within<T: RebaseOps + ?Sized>(
    backend: &T,
    loc: &GitLoc,
    sha: &str,
    identity: Option<&str>,
    date: Option<&str>,
    opts: &RebaseOpts,
    wait: Duration,
) -> Result<()> {
    let (name, email, normalized_date) = parse_author_metadata(identity, date)?;
    let sha = op::revision(sha)?;
    refuse_existing_rebase(loc)?;

    with_rebase_txn(loc, &["rebase", "-i"], wait, || {
        let selected = run_read(
            loc,
            &["rev-parse", "--verify", &format!("{sha}^{{commit}}")],
        )?;
        let head = head_oid(loc)?;
        let is_head = selected.trim() == head;
        let amend = |loc: &GitLoc| -> Result<()> {
            let mut args = gpg_args(opts.override_gpg).to_vec();
            args.extend([
                "commit",
                "--amend",
                "--only",
                "--allow-empty",
                "--allow-empty-message",
                "--no-verify",
                "--no-edit",
                "--cleanup=verbatim",
            ]);
            let author = match (name.as_deref(), email.as_deref()) {
                (Some(name), Some(email)) => Some(format!("{name} <{email}>")),
                _ => None,
            };
            if let Some(author) = author.as_deref() {
                args.push("--author");
                args.push(author);
            }
            if let Some(date) = normalized_date.as_deref() {
                args.push("--date");
                args.push(date);
            }
            run_w(loc, &[], &args).map(|_| ())
        };
        if is_head {
            return amend(loc);
        }

        let (status, _) = run_status(loc, &["diff", "--cached", "--quiet"])?;
        let staged = match status {
            0 => false,
            1 => true,
            code => bail!("cannot inspect staged changes (git exited {code})"),
        };
        let parked_stash = if staged {
            run_w(
                loc,
                &[],
                &[
                    "stash",
                    "push",
                    "--staged",
                    "--quiet",
                    "-m",
                    "thegn author update",
                ],
            )
            .context("park staged changes for the author update rebase")?;
            Some(
                run_read(loc, &["rev-parse", "--verify", "refs/stash"])
                    .context("identify staged changes parked for the author update")?
                    .trim()
                    .to_owned(),
            )
        } else {
            None
        };
        let rewrite = || -> Result<()> {
            let base = base_for(loc, sha)?;
            let todo = todo_for(loc, &base)?;
            let todo = retag(&todo, &[sha], TodoAction::Edit)?;
            match rebase_with_todo(loc, &base, &todo, opts)? {
                RebaseOutcome::Paused => {
                    let state = backend.rebase_status(loc)?;
                    if !matches!(state, RebaseState::Running(ref status) if status.stopped_sha.as_deref().is_some_and(|stopped| stopped == selected.trim()))
                    {
                        bail!("rebase did not stop at the selected commit");
                    }
                }
                RebaseOutcome::Conflict => {
                    bail!("rebase hit a conflict before the author update stop")
                }
                RebaseOutcome::Done => bail!("rebase did not stop at the selected commit"),
            }
            amend(loc)?;
            match backend.rebase_continue(loc)? {
                RebaseOutcome::Done => Ok(()),
                RebaseOutcome::Conflict => {
                    bail!("conflict while replaying commits after the author update")
                }
                RebaseOutcome::Paused => {
                    bail!("rebase paused unexpectedly after the author update")
                }
            }
        };
        let result = rewrite();
        if let Some(stash_id) = parked_stash.as_deref() {
            if has_rebase_state(loc).with_context(|| {
                format!("check sequencer state before restoring staged stash {stash_id}")
            })? {
                return match result {
                    Err(error) => Err(error.context(format!(
                        "staged changes remain parked in stash {stash_id}; finish or abort the rebase before restoring them"
                    ))),
                    Ok(()) => bail!(
                        "rebase remains paused; staged changes remain parked in stash {stash_id}"
                    ),
                };
            }
            restore_author_update_stash(loc, stash_id)?;
        }
        result
    })
}

fn rebase_marker_present(loc: &GitLoc, rel: &str) -> Result<bool> {
    loc.git_path_present_checked(rel)
        .with_context(|| format!("probe sequencer marker {rel}"))
}

fn has_rebase_state(loc: &GitLoc) -> Result<bool> {
    for marker in [
        "rebase-merge/onto",
        "rebase-merge/head-name",
        "rebase-merge/git-rebase-todo",
        "rebase-merge/done",
        "rebase-merge/stopped-sha",
    ] {
        if rebase_marker_present(loc, marker)? {
            return Ok(true);
        }
    }
    for marker in APPLY_BACKEND_MARKERS {
        if rebase_marker_present(loc, marker)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn refuse_existing_rebase(loc: &GitLoc) -> Result<()> {
    if has_rebase_state(loc)? {
        bail!("cannot amend author metadata while a rebase or sequencer is already in progress");
    }
    Ok(())
}

fn restore_author_update_stash(loc: &GitLoc, stash_id: &str) -> Result<()> {
    run_w(loc, &[], &["stash", "apply", "--index", stash_id]).with_context(|| {
        format!("restore staged changes from stash {stash_id}; recover it manually if needed")
    })?;
    let (code, stdout) = run_status(loc, &["stash", "list", "--format=%gd%x1f%H"])
        .with_context(|| format!("locate restored stash {stash_id}"))?;
    if code != 0 {
        bail!(
            "staged changes restored from stash {stash_id}, but its stash entry could not be located (git exited {code})"
        );
    }
    let selector = stdout.lines().find_map(|line| {
        let (selector, oid) = line.split_once('\u{1f}')?;
        (oid == stash_id).then_some(selector)
    });
    if selector.is_some() {
        let (current_code, current) = run_status(loc, &["stash", "list", "--format=%gd%x1f%H"])
            .with_context(|| format!("verify stash {stash_id} before removing it"))?;
        if current_code != 0 {
            bail!(
                "staged changes restored, but stash {stash_id} could not be verified for removal"
            );
        }
        let current_selector = current.lines().find_map(|line| {
            let (selector, oid) = line.split_once('\u{1f}')?;
            (oid == stash_id).then_some(selector)
        });
        if let Some(selector) = current_selector {
            run_w(loc, &[], &["stash", "drop", selector]).with_context(|| {
                format!("staged changes were restored, but stash {stash_id} could not be removed")
            })?;
        }
    }
    Ok(())
}

fn rewrite_live_todo_within(
    loc: &GitLoc,
    todo: &[TodoEntry],
    baseline: Option<&[TodoEntry]>,
    wait: Duration,
) -> Result<()> {
    let bytes = serialize_todo(todo);
    if let GitLoc::Local(worktree) = loc {
        let _lock =
            super::require_mutation_lock_within(worktree, &["rebase-todo", "rewrite"], wait)?;
        let Some((path, disk)) = read_local_pending_todo(loc)? else {
            bail!("no interactive rebase in progress");
        };
        if !validate_todo_edit(&disk, todo, baseline)? {
            return Ok(());
        }
        return replace_local_pending_todo(&path, &disk, bytes.as_bytes())
            .context("rewrite live rebase todo");
    }
    let Some(disk) = read_rebase_marker(loc, "rebase-merge/git-rebase-todo")? else {
        bail!("no interactive rebase in progress");
    };
    if !validate_todo_edit(&disk, todo, baseline)? {
        return Ok(());
    }
    loc.write_git_path_if_unchanged("rebase-merge/git-rebase-todo", &disk, bytes.as_bytes())
        .context("rewrite live rebase todo")
}

/// Permit checked edits only when their parsed representation accounts for
/// every byte that serialization would replace. A no-op leaves the original
/// bytes untouched, including comments and line endings.
fn validate_todo_edit(
    disk: &[u8],
    todo: &[TodoEntry],
    baseline: Option<&[TodoEntry]>,
) -> Result<bool> {
    let Some(baseline) = baseline else {
        return Ok(true);
    };
    let text = String::from_utf8(disk.to_vec())
        .map_err(|_| anyhow!("rebase todo is not valid UTF-8; refusing a lossy rewrite"))?;
    let parsed = parse_todo(&text);
    if parsed != baseline {
        bail!("rebase todo changed on disk — reload the editor before rewriting");
    }
    if todo == baseline {
        return Ok(false);
    }
    if serialize_todo(&parsed).as_bytes() != disk {
        bail!(
            "rebase todo contains formatting or comments that cannot be preserved; \
             refusing a lossy rewrite"
        );
    }
    Ok(true)
}

impl<T: GitBackend + ?Sized> RebaseOps for T {}

#[cfg(test)]
mod tests {
    use super::super::testutil::{TestRepo, git_in};
    use super::super::{CliGit, MergeKind};
    use super::*;

    #[test]
    fn live_todo_path_outside_a_repository_names_gits_reason() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let result = read_local_pending_todo(&GitLoc::Local(dir.path().to_path_buf()));

        assert!(result.is_err(), "expected a non-repository error");
        let error = result.err().unwrap();
        assert!(
            format!("{error:#}").contains("not a git repository"),
            "unexpected error: {error:#}"
        );
    }

    /// A throwaway repo with local identity and deterministic rebase
    /// settings: the ops under test shell out with the ambient environment,
    /// so the developer's real global config (gpg signing, autostash) must
    /// be overridden repo-locally for hermetic runs.
    fn repo(tag: &str) -> TestRepo {
        let r = TestRepo::new(tag);
        for (k, v) in [
            ("user.name", "t"),
            ("user.email", "t@e"),
            ("commit.gpgsign", "false"),
            ("rebase.autostash", "false"),
        ] {
            git_in(&r.dir, &["config", k, v]);
        }
        r
    }

    /// c1..c4, each adding a distinct file — reorders/squashes are
    /// conflict-free and every commit carries tree content.
    fn linear(tag: &str) -> TestRepo {
        let r = repo(tag);
        r.commit_file("f1.txt", "1\n", "c1");
        r.commit_file("f2.txt", "2\n", "c2");
        r.commit_file("f3.txt", "3\n", "c3");
        r.commit_file("f4.txt", "4\n", "c4");
        r
    }

    /// c2 and c3 rewrite the same line of the same file (any rewrite that
    /// detaches c3 from c2 conflicts); c4 is independent.
    fn conflicting(tag: &str) -> TestRepo {
        let r = repo(tag);
        r.commit_file("f.txt", "base\n", "c1");
        r.commit_file("f.txt", "two\n", "c2");
        r.commit_file("f.txt", "three\n", "c3");
        r.commit_file("f4.txt", "4\n", "c4");
        r
    }

    fn opts() -> RebaseOpts {
        RebaseOpts::default()
    }

    #[test]
    fn rebase_todo_log_argv_disables_signature_and_color_output() {
        assert_eq!(
            todo_log_args("base..HEAD", true),
            vec![
                "log",
                "--reverse",
                "--no-show-signature",
                "--color=never",
                "--format=%x1f%H%x1f%s",
                "base..HEAD",
            ]
        );
        assert_eq!(
            todo_log_args("base..HEAD", false),
            vec!["log", "--reverse", "--format=%x1f%H%x1f%s", "base..HEAD",]
        );
    }

    #[test]
    fn rebase_branch_refuses_a_leading_dash_ref() {
        // Operand validation refuses an option-like revision before git runs,
        // even though the argv also ends options with `--`.
        let r = linear("rebase-leading-dash-ref");
        git_in(&r.dir, &["update-ref", "refs/heads/--help", "HEAD"]);
        let head = r.head();

        assert!(CliGit.rebase_branch(&r.loc(), "--help", &opts()).is_err());
        assert_eq!(r.head(), head);
    }

    #[test]
    fn rebase_txn_retag_refuses_while_another_thread_holds_the_lock() {
        let r = linear("rebase-retag-txn");
        let loc = r.loc();
        let head = r.head();
        let target = r.out(&["rev-parse", "HEAD~1"]).trim().to_owned();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worktree = r.dir.clone();
        let holder = std::thread::spawn(move || {
            let txn =
                thegn_core::util::begin_git_mutation(&worktree, Duration::from_secs(5)).unwrap();
            ready_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            drop(txn);
        });
        ready_rx.recv().unwrap();

        let error = rebase_retag_within(
            &loc,
            &target,
            &[&target],
            TodoAction::Drop,
            &opts(),
            Duration::from_millis(100),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("refusing git rebase -i: repository mutation lock"),
            "{error:#}"
        );
        assert_eq!(r.head(), head);

        release_tx.send(()).unwrap();
        holder.join().unwrap();
    }

    #[test]
    fn rebase_txn_reword_refuses_while_another_thread_holds_the_lock() {
        let r = linear("rebase-reword-txn");
        let loc = r.loc();
        std::fs::write(r.dir.join("staged.txt"), "staged\n").unwrap();
        git_in(&r.dir, &["add", "staged.txt"]);
        let head = r.head();
        let target = r.out(&["rev-parse", "HEAD~1"]).trim().to_owned();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worktree = r.dir.clone();
        let holder = std::thread::spawn(move || {
            let txn =
                thegn_core::util::begin_git_mutation(&worktree, Duration::from_secs(5)).unwrap();
            ready_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            drop(txn);
        });
        ready_rx.recv().unwrap();

        let error = reword_within(
            &CliGit,
            &loc,
            &target,
            "rewritten",
            &opts(),
            Duration::from_millis(100),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("refusing git rebase -i: repository mutation lock"),
            "{error:#}"
        );
        assert_eq!(r.head(), head);
        assert!(CliGit.stash_list(&loc).unwrap().is_empty());

        release_tx.send(()).unwrap();
        holder.join().unwrap();
    }

    fn flock_available() -> bool {
        std::process::Command::new("sh")
            .args(["-c", "command -v flock >/dev/null 2>&1"])
            .status()
            .is_ok_and(|status| status.success())
    }

    /// File names in HEAD's tree.
    fn tree(r: &TestRepo) -> String {
        r.out(&["ls-tree", "--name-only", "HEAD"])
    }

    /// File names touched by `sha`.
    fn touched(r: &TestRepo, sha: &str) -> String {
        r.out(&["show", "--name-only", "--format=", sha])
    }

    #[test]
    fn rebase_bails_when_head_advances_after_the_todo_is_built() {
        // Build the pick-everything todo for c2^..HEAD, then let a new commit land
        // on the branch (as a concurrent agent would). Applying the stale todo must
        // refuse — git rebase would otherwise silently drop c5 from history.
        let r = linear("head-advance");
        let c2 = r.sha_of("c2");
        let base = base_for(&r.loc(), &c2).unwrap();
        let todo = CliGit.rebase_todo_for(&r.loc(), &c2).unwrap();

        // HEAD advances out from under the built todo.
        r.commit_file("f5.txt", "5\n", "c5");
        let head_before = r.out(&["rev-parse", "HEAD"]);

        let err = CliGit
            .rebase_interactive(&r.loc(), &base, &todo, &opts())
            .unwrap_err();
        assert!(
            err.to_string().contains("branch advanced"),
            "expected a branch-advanced bail, got: {err}"
        );
        // The branch is untouched — c5 is still there.
        assert_eq!(r.out(&["rev-parse", "HEAD"]), head_before);
        assert_eq!(r.subjects(), ["c5", "c4", "c3", "c2", "c1"]);
    }

    #[test]
    fn rebase_refuses_when_head_moves_after_the_plan_is_verified() {
        let r = linear("head-pin");
        let c2 = r.sha_of("c2");
        let base = base_for(&r.loc(), &c2).unwrap();
        let todo = CliGit.rebase_todo_for(&r.loc(), &c2).unwrap();

        let mut moved = false;
        let error = rebase_with_todo_pinned(&r.loc(), &base, &todo, &opts(), &mut || {
            r.commit_file("f5.txt", "5\n", "c5");
            moved = true;
        })
        .unwrap_err();

        assert!(moved);
        assert!(
            format!("{error:#}").contains("HEAD moved"),
            "unexpected error: {error:#}"
        );
        assert_eq!(r.subjects(), ["c5", "c4", "c3", "c2", "c1"]);
        assert!(
            !r.dir
                .join(r.out(&["rev-parse", "--git-path", "rebase-merge"]))
                .exists()
        );
        assert!(std::fs::read_dir(r.dir.join(".git")).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("thegn-todo-")
        }));
    }

    #[test]
    fn rebase_with_todo_pinned_completes_when_head_is_stable() {
        let r = linear("head-pin-stable");
        let c2 = r.sha_of("c2");
        let base = base_for(&r.loc(), &c2).unwrap();
        let todo = CliGit.rebase_todo_for(&r.loc(), &c2).unwrap();

        let outcome = rebase_with_todo_pinned(&r.loc(), &base, &todo, &opts(), &mut || {}).unwrap();

        assert_eq!(outcome, RebaseOutcome::Done);
        assert_eq!(r.subjects(), ["c4", "c3", "c2", "c1"]);
    }

    /// Regression: another process can start a rebase after the initial
    /// preflight. Even when it stops at the current HEAD so HEAD's object id is
    /// unchanged, the launch must refuse and leave that rebase's state intact.
    #[test]
    fn launch_refuses_a_rebase_started_after_preflight_with_unchanged_head() {
        let r = linear("rebase-started-before-launch");
        let c2 = r.sha_of("c2");
        let base = base_for(&r.loc(), &c2).unwrap();
        let todo = CliGit.rebase_todo_for(&r.loc(), &c2).unwrap();
        let head = r.head();
        let todo_path = r.dir.join(".git/rebase-merge/git-rebase-todo");
        let stop_base = base_for(&r.loc(), &head).unwrap();
        let committer = r.out(&["show", "-s", "--format=%cd", "--date=raw", &head]);
        let editor = r.dir.join(".git/seq-editor-stop.sh");
        std::fs::write(
            &editor,
            format!("#!/bin/sh\nprintf 'edit {head} c4\\n' > \"$1\"\n"),
        )
        .unwrap();

        let mut foreign_todo = Vec::new();
        let mut started = false;
        let error = rebase_with_todo_pinned(&r.loc(), &base, &todo, &opts(), &mut || {
            let out = thegn_core::util::git_cmd(&r.dir)
                .args(["rebase", "-i", stop_base.as_str()])
                .env("GIT_SEQUENCE_EDITOR", "sh .git/seq-editor-stop.sh")
                .env("GIT_EDITOR", ":")
                .env("GIT_COMMITTER_DATE", &committer)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@e")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@e")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "start paused rebase: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(r.head(), head, "the paused rebase rewrote HEAD");
            foreign_todo = std::fs::read(&todo_path).unwrap();
            started = true;
        })
        .unwrap_err();

        assert!(started);
        assert!(
            format!("{error:#}").contains("already in progress"),
            "{error:#}"
        );
        assert_eq!(r.head(), head, "the other rebase's HEAD was changed");
        assert_eq!(r.subjects(), ["c4", "c3", "c2", "c1"]);
        assert!(
            r.dir.join(".git/rebase-merge/onto").exists(),
            "the other rebase's state was removed"
        );
        assert_eq!(
            std::fs::read(&todo_path).unwrap(),
            foreign_todo,
            "the other rebase's todo was replaced"
        );
        assert!(std::fs::read_dir(r.dir.join(".git")).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("thegn-todo-")
        }));
        CliGit.rebase_abort(&r.loc()).unwrap();
    }

    #[test]
    fn rebase_todo_since_plans_commits_after_the_mark() {
        let r = repo("marked-base-todo");
        r.commit_file("c0.txt", "0\n", "c0");
        r.commit_file("c1.txt", "1\n", "c1");
        r.commit_file("c2.txt", "2\n", "c2");
        r.commit_file("c3.txt", "3\n", "c3");
        let c1 = r.sha_of("c1");
        let todo = CliGit.rebase_todo_since(&r.loc(), &c1).unwrap();
        assert_eq!(
            todo.iter()
                .map(|entry| entry.subject.as_str())
                .collect::<Vec<_>>(),
            ["c2", "c3"]
        );
    }

    #[test]
    fn rebase_todo_since_refuses_head_and_non_ancestors() {
        let r = linear("marked-base-invalid");
        let head = r.out(&["rev-parse", "HEAD"]);
        let head_error = CliGit.rebase_todo_since(&r.loc(), &head).unwrap_err();
        assert!(head_error.to_string().contains("marked base is HEAD"));

        let c1 = r.sha_of("c1");
        git_in(&r.dir, &["checkout", "-b", "sibling", &c1]);
        r.commit_file("sibling.txt", "sibling\n", "sibling");
        let sibling = r.out(&["rev-parse", "HEAD"]);
        git_in(&r.dir, &["checkout", "-"]);
        let sibling_error = CliGit.rebase_todo_since(&r.loc(), &sibling).unwrap_err();
        assert!(sibling_error.to_string().contains("not an ancestor"));
    }

    #[test]
    fn rebase_todo_since_explains_when_the_mark_is_missing() {
        let r = linear("marked-base-missing");
        let missing = "0123456789012345678901234567890123456789";
        let error = CliGit.rebase_todo_since(&r.loc(), missing).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("marked base no longer exists; press B to re-mark")
        );
    }

    fn entry(action: TodoAction, sha: &str) -> TodoEntry {
        TodoEntry {
            action,
            sha: sha.to_string(),
            subject: "s".to_string(),
        }
    }

    /// Regression: verifying a plan spawned one `git rev-parse` per todo
    /// entry. Full ids already in the range need no process, and abbreviated
    /// ids share one.
    #[test]
    fn planned_commit_ids_resolve_without_a_process_per_entry() {
        let full: Vec<String> = (0..300)
            .map(|i| format!("{:08x}{:032x}", i + 1, 0))
            .collect();
        let expected: std::collections::HashSet<&str> = full.iter().map(String::as_str).collect();
        let mut todo: Vec<TodoEntry> = full
            .iter()
            .map(|sha| entry(TodoAction::Pick, sha))
            .collect();
        todo.push(entry(TodoAction::Break, ""));
        let mut calls = 0;
        let planned = planned_commit_ids(&todo, 40, &expected, &mut |_| {
            calls += 1;
            Ok(String::new())
        })
        .unwrap();
        assert_eq!(calls, 0, "full ids in the range must not spawn git");
        assert_eq!(planned, full);

        // Panel-style abbreviated ids: one batched resolve for all of them.
        for item in &mut todo {
            item.sha.truncate(8);
        }
        let mut batches = Vec::new();
        let planned = planned_commit_ids(&todo, 40, &expected, &mut |expressions| {
            batches.push(expressions.len());
            Ok(expressions
                .iter()
                .map(|expression| {
                    let short = expression.strip_suffix("^{commit}").unwrap();
                    format!("{short:0<40}\n")
                })
                .collect())
        })
        .unwrap();
        assert_eq!(batches, [300], "300 entries must share one git process");
        assert_eq!(planned, full);
    }

    /// Regression: 512 long SHA-256 abbreviations overflow the Windows command
    /// line. Batches are bounded by bytes and still resolve every entry.
    #[test]
    fn planned_commit_ids_bound_sha256_argument_batches() {
        let count = 600;
        let todo: Vec<TodoEntry> = (0..count)
            .map(|i| entry(TodoAction::Pick, &format!("{:063x}", i + 1)))
            .collect();
        let expected_ids: Vec<String> = (0..count).map(|i| format!("{:064x}", i + 1)).collect();
        let none: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut batch_sizes: Vec<usize> = Vec::new();
        let planned = planned_commit_ids(&todo, 64, &none, &mut |expressions| {
            for expression in expressions {
                assert_eq!(expression.len(), 63 + "^{commit}".len());
            }
            let bytes: usize = expressions
                .iter()
                .map(|expression| expression.len() + 1)
                .sum();
            assert!(
                bytes <= PLANNED_ID_ARG_BUDGET,
                "batch argv too large: {bytes}"
            );
            batch_sizes.push(bytes);
            Ok(expressions
                .iter()
                .map(|expression| {
                    let short = expression.strip_suffix("^{commit}").unwrap();
                    let value = usize::from_str_radix(short, 16).unwrap();
                    format!("{value:064x}\n")
                })
                .collect())
        })
        .unwrap();
        assert_eq!(planned, expected_ids);
        assert!(batch_sizes.len() > 1, "must split into multiple processes");
        assert!(batch_sizes.iter().all(|&bytes| bytes > 0));

        // An over-budget expression still resolves, in its own process.
        let long = format!("HEAD~{}", "a".repeat(PLANNED_ID_ARG_BUDGET));
        let mut long_batches = Vec::new();
        let planned = planned_commit_ids(
            &[
                entry(TodoAction::Pick, &long),
                entry(TodoAction::Pick, "abc1234"),
            ],
            40,
            &none,
            &mut |expressions| {
                long_batches.push(expressions.len());
                Ok(expressions
                    .iter()
                    .map(|_| format!("{:040x}\n", 7))
                    .collect())
            },
        )
        .unwrap();
        assert_eq!(long_batches, [1, 1]);
        assert_eq!(planned, [format!("{:040x}", 7), format!("{:040x}", 7)]);
    }

    #[test]
    fn planned_commit_ids_refuse_unresolved_or_option_shaped_entries() {
        let todo = [
            entry(TodoAction::Pick, "abc1234"),
            entry(TodoAction::Drop, "def5678"),
        ];
        let none: std::collections::HashSet<&str> = std::collections::HashSet::new();
        // git answered for only one of the two expressions.
        let error =
            planned_commit_ids(&todo, 40, &none, &mut |_| Ok(format!("{:040x}\n", 1))).unwrap_err();
        assert!(error.to_string().contains("every planned todo entry"));
        // A 40-digit id is still an abbreviation in a 64-digit repository.
        let mut asked = 0;
        let sha1_len = format!("{:040x}", 7);
        planned_commit_ids(
            &[entry(TodoAction::Pick, &sha1_len)],
            64,
            &none,
            &mut |batch| {
                asked += batch.len();
                Ok(format!("{:064x}\n", 7))
            },
        )
        .unwrap();
        assert_eq!(asked, 1);
        // A full-length id outside the expected range still goes through git
        // (it may be an annotated tag object id).
        let full_not_in_range = format!("{:040x}", 9);
        let mut resolved = 0;
        let planned = planned_commit_ids(
            &[entry(TodoAction::Pick, &full_not_in_range)],
            40,
            &none,
            &mut |batch| {
                resolved += batch.len();
                Ok(format!("{:040x}\n", 7))
            },
        )
        .unwrap();
        assert_eq!(resolved, 1);
        assert_eq!(planned, [format!("{:040x}", 7)]);
        let mut calls = 0;
        let error = planned_commit_ids(&[entry(TodoAction::Pick, "--all")], 40, &none, &mut |_| {
            calls += 1;
            Ok(String::new())
        })
        .unwrap_err();
        assert!(error.to_string().contains("not a commit id"));
        assert_eq!(calls, 0);
    }

    #[test]
    fn rebase_bails_when_todo_duplicates_a_commit() {
        let r = linear("todo-range-mismatch");
        let c2 = r.sha_of("c2");
        let base = base_for(&r.loc(), &c2).unwrap();
        let mut todo = CliGit.rebase_todo_for(&r.loc(), &c2).unwrap();
        todo.push(todo[0].clone());
        let before = r.out(&["rev-parse", "HEAD"]);
        let error = CliGit
            .rebase_interactive(&r.loc(), &base, &todo, &opts())
            .unwrap_err();
        assert!(error.to_string().contains("exactly cover"));
        assert_eq!(r.out(&["rev-parse", "HEAD"]), before);
    }

    #[test]
    fn rebase_interactive_allows_intentional_todo_reordering() {
        let r = linear("todo-range-reordered");
        let c2 = r.sha_of("c2");
        let base = base_for(&r.loc(), &c2).unwrap();
        let mut todo = CliGit.rebase_todo_for(&r.loc(), &c2).unwrap();
        todo.swap(0, 1);
        let before = r.out(&["rev-parse", "HEAD"]);

        let outcome = CliGit
            .rebase_interactive(&r.loc(), &base, &todo, &opts())
            .unwrap();

        assert_eq!(outcome, RebaseOutcome::Done);
        assert_ne!(r.out(&["rev-parse", "HEAD"]), before);
        assert_eq!(r.subjects(), ["c4", "c2", "c3", "c1"]);
    }

    #[test]
    fn rebase_interactive_refuses_merge_source_range_before_staging() {
        let r = repo("interactive-merge-source-range");
        r.commit_file("base.txt", "base\n", "base");
        let base = r.sha_of("base");
        r.out(&["checkout", "-q", "-b", "topic"]);
        r.commit_file("topic.txt", "topic\n", "topic");
        r.out(&["checkout", "-q", "main"]);
        r.commit_file("main.txt", "main\n", "main");
        r.out(&["merge", "--no-ff", "topic", "-m", "merge"]);
        let range = format!("{base}..HEAD");
        let todo_output = r.out(&todo_log_args(&range, true));
        let todo = todo_from_log(&todo_output).unwrap();
        let before = r.out(&["rev-parse", "HEAD"]);

        let error = CliGit
            .rebase_interactive(&r.loc(), &base, &todo, &opts())
            .unwrap_err();

        assert!(format!("{error:#}").contains("merge commits"));
        assert_eq!(r.out(&["rev-parse", "HEAD"]), before);
        assert!(!r.dir.join(".git/rebase-merge").exists());
    }

    #[test]
    fn remote_rebase_handoff_refuses_before_staging() {
        let r = linear("remote-rebase-handoff-refused");
        let c2 = r.sha_of("c2");
        let base = base_for(&r.loc(), &c2).unwrap();
        let todo = CliGit.rebase_todo_for(&r.loc(), &c2).unwrap();
        let remote = GitLoc::provider(vec!["env".into()], r.dir.to_string_lossy());
        let before = r.out(&["rev-parse", "HEAD"]);

        let error = CliGit
            .rebase_interactive(&remote, &base, &todo, &opts())
            .unwrap_err();

        assert!(format!("{error:#}").contains("cannot pin the approved todo bytes"));
        assert_eq!(r.out(&["rev-parse", "HEAD"]), before);
        assert!(!r.dir.join(".git/rebase-merge").exists());
        assert!(std::fs::read_dir(r.dir.join(".git")).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("thegn-todo-")
        }));
    }

    #[test]
    fn interactive_rebase_resolves_panel_style_short_sha_todos() {
        let r = linear("short-sha-todo");
        let c2 = r.sha_of("c2");
        let base = base_for(&r.loc(), &c2).unwrap();
        let mut todo = CliGit.rebase_todo_for(&r.loc(), &c2).unwrap();
        for entry in &mut todo {
            entry.sha.truncate(8);
        }

        assert_eq!(
            CliGit
                .rebase_interactive(&r.loc(), &base, &todo, &opts())
                .unwrap(),
            RebaseOutcome::Done
        );
        assert_eq!(r.subjects(), ["c4", "c3", "c2", "c1"]);
    }

    #[test]
    fn interactive_rebase_resolves_annotated_tag_object_id_todo() {
        let r = linear("annotated-tag-todo");
        let c2 = r.sha_of("c2");
        let base = base_for(&r.loc(), &c2).unwrap();
        r.out(&["tag", "-a", "-m", "tag c2", "tag-c2", &c2]);
        let tag_oid = r.out(&["rev-parse", "tag-c2"]);
        assert_ne!(tag_oid, c2);
        let mut todo = CliGit.rebase_todo_for(&r.loc(), &c2).unwrap();
        todo.iter_mut()
            .find(|entry| entry.sha == c2)
            .expect("todo has c2")
            .sha = tag_oid;

        assert_eq!(
            CliGit
                .rebase_interactive(&r.loc(), &base, &todo, &opts())
                .unwrap(),
            RebaseOutcome::Done
        );
        assert_eq!(r.subjects(), ["c4", "c3", "c2", "c1"]);
    }

    #[test]
    fn base_for_uses_root_only_for_a_verified_root_commit() {
        let r = repo("base-for-root");
        r.commit_file("root.txt", "root\n", "root");
        let root = r.sha_of("root");
        assert_eq!(base_for(&r.loc(), &root).unwrap(), "--root");
        r.commit_file("child.txt", "child\n", "child");
        let child = r.sha_of("child");
        assert_eq!(base_for(&r.loc(), &child).unwrap(), root);
        assert!(base_for(&r.loc(), "deadbeef-deadbeef").is_err());
    }

    #[test]
    fn base_for_explains_that_merge_targets_are_unsupported() {
        let r = repo("base-for-merge");
        r.commit_file("base.txt", "base\n", "base");
        r.out(&["checkout", "-q", "-b", "topic"]);
        r.commit_file("topic.txt", "topic\n", "topic");
        r.out(&["checkout", "-q", "main"]);
        r.commit_file("main.txt", "main\n", "main");
        r.out(&["merge", "--no-ff", "topic", "-m", "merge"]);
        let merge = r.out(&["rev-parse", "HEAD"]);

        let error = base_for(&r.loc(), merge.trim()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("merge commits cannot be rebased here")
        );
    }

    #[test]
    fn shallow_boundary_is_not_treated_as_a_root_commit() {
        let src = linear("shallow-src");
        let dst = repo("shallow-dst");
        let source_url = format!("file://{}", src.dir.display());
        dst.out(&["fetch", "-q", "--depth", "2", &source_url, "main"]);
        dst.out(&["reset", "-q", "--hard", "FETCH_HEAD"]);
        assert_eq!(dst.out(&["rev-parse", "--is-shallow-repository"]), "true");

        let boundary = dst.sha_of("c3");
        let error = base_for(&dst.loc(), &boundary).unwrap_err();
        assert!(
            error.to_string().contains("shallow-clone boundary"),
            "unexpected error: {error:#}"
        );

        let c4 = dst.sha_of("c4");
        assert_eq!(base_for(&dst.loc(), &c4).unwrap(), boundary);
    }

    #[test]
    fn shallow_boundary_rewrite_is_refused_without_touching_the_repo() {
        let src = linear("shallow-rewrite-src");
        let dst = repo("shallow-rewrite-dst");
        let source_url = format!("file://{}", src.dir.display());
        dst.out(&["fetch", "-q", "--depth", "2", &source_url, "main"]);
        dst.out(&["reset", "-q", "--hard", "FETCH_HEAD"]);
        assert_eq!(dst.out(&["rev-parse", "--is-shallow-repository"]), "true");

        let boundary = dst.sha_of("c3");
        let head = dst.head();
        let retag_error = CliGit
            .rebase_retag(
                &dst.loc(),
                &boundary,
                &[&boundary],
                TodoAction::Drop,
                &opts(),
            )
            .unwrap_err();
        assert!(
            retag_error.to_string().contains("shallow-clone boundary"),
            "unexpected error: {retag_error:#}"
        );
        let todo_error = CliGit.rebase_todo_for(&dst.loc(), &boundary).unwrap_err();
        assert!(
            todo_error.to_string().contains("shallow-clone boundary"),
            "unexpected error: {todo_error:#}"
        );

        assert_eq!(dst.head(), head);
        let rebase_dir = dst.out(&["rev-parse", "--git-path", "rebase-merge"]);
        assert!(!dst.dir.join(rebase_dir).exists());
    }

    #[test]
    fn failed_range_probe_starts_no_rebase() {
        let r = linear("failed-range-probe");
        let c2 = r.sha_of("c2");
        let base = base_for(&r.loc(), &c2).unwrap();
        let todo = CliGit.rebase_todo_for(&r.loc(), &c2).unwrap();
        r.out(&["symbolic-ref", "HEAD", "refs/heads/missing"]);

        let error = CliGit
            .rebase_interactive(&r.loc(), &base, &todo, &opts())
            .unwrap_err();
        r.out(&["symbolic-ref", "HEAD", "refs/heads/main"]);

        assert!(
            format!("{error:#}").contains("verify rebase range"),
            "unexpected error: {error:#}"
        );
        assert_eq!(r.out(&["rev-parse", "refs/heads/main"]), r.sha_of("c4"));
        let rebase_dir = r.out(&["rev-parse", "--git-path", "rebase-merge"]);
        assert!(!r.dir.join(rebase_dir).exists());
    }

    #[test]
    fn failed_parent_probe_never_selects_root() {
        let r = linear("failed-parent-probe");
        let error = base_for(&r.loc(), &"0".repeat(40)).unwrap_err();
        assert!(
            format!("{error:#}").contains("verify rebase target"),
            "unexpected parent-probe error: {error:#}"
        );
        assert!(
            !format!("{error:#}").contains("shallow-clone boundary"),
            "a failed parent probe must not be classified as a shallow boundary: {error:#}"
        );

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let error =
            base_for(&GitLoc::Local(dir.path().to_path_buf()), &"0".repeat(40)).unwrap_err();
        assert!(
            format!("{error:#}").contains("verify rebase target"),
            "unexpected parent-probe error outside a repository: {error:#}"
        );
        assert!(
            !format!("{error:#}").contains("shallow-clone boundary"),
            "a failed parent probe must not be classified as a shallow boundary: {error:#}"
        );
    }

    #[test]
    fn unreadable_local_rebase_marker_is_unknown_not_absence() {
        let r = repo("unreadable-rebase-marker");
        std::fs::create_dir_all(r.dir.join(".git/rebase-merge/onto")).unwrap();
        let error = read_rebase_marker(&r.loc(), "rebase-merge/onto")
            .expect_err("a directory at the marker path is unreadable, not absent");
        assert!(error.to_string().contains("read sequencer marker"));
        assert!(matches!(
            CliGit.rebase_status(&r.loc()).unwrap(),
            RebaseState::Unknown(reason) if reason.contains("read sequencer marker")
        ));
    }

    /// Regression: the active-sequencer preflight only needs presence, so a
    /// nonregular marker such as a FIFO must refuse promptly rather than block
    /// opening it while holding the mutation lock.
    #[cfg(unix)]
    #[test]
    fn nonregular_rebase_marker_is_refused_promptly_without_mutation() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let r = linear("fifo-rebase-marker");
        let rebase_dir = r
            .dir
            .join(r.out(&["rev-parse", "--git-path", "rebase-merge"]));
        std::fs::create_dir_all(&rebase_dir).unwrap();
        let fifo = rebase_dir.join("head-name");
        let path = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `path` is a valid nul-terminated path and the mode is a valid
        // permission mask for the FIFO fixture.
        let result = unsafe { libc::mkfifo(path.as_ptr(), 0o600) };
        assert_eq!(
            result,
            0,
            "create FIFO fixture: {}",
            std::io::Error::last_os_error()
        );
        let head = r.head();
        let c2 = r.sha_of("c2");
        let loc = r.loc();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let outcome = CliGit
                .reword(&loc, &c2, "c2 reworded", &opts())
                .map_err(|error| format!("{error:#}"));
            tx.send(outcome).unwrap();
        });
        let outcome = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("rebase preflight blocked on a nonregular marker");
        let error = outcome.expect_err("a nonregular marker must refuse");
        assert!(error.contains("already in progress"), "{error}");
        assert_eq!(r.head(), head);
        assert_eq!(r.subjects(), ["c4", "c3", "c2", "c1"]);
        assert!(!rebase_dir.join("onto").exists());
        assert!(CliGit.stash_list(&r.loc()).unwrap().is_empty());
    }

    #[test]
    fn rebase_status_before_first_command_reports_empty_done() {
        let r = linear("rebase-status-no-done");
        let c2 = r.sha_of("c2");
        let c3 = r.sha_of("c3");
        let rel = r.out(&["rev-parse", "--git-path", "rebase-merge"]);
        let rebase_dir = r.dir.join(rel.trim());
        std::fs::create_dir_all(&rebase_dir).unwrap();
        std::fs::write(rebase_dir.join("onto"), format!("{c2}\n")).unwrap();
        std::fs::write(rebase_dir.join("head-name"), "refs/heads/main\n").unwrap();
        std::fs::write(
            rebase_dir.join("git-rebase-todo"),
            format!("pick {c3} c3\n"),
        )
        .unwrap();

        let RebaseState::Running(status) = CliGit.rebase_status(&r.loc()).unwrap() else {
            panic!("rebase markers indicate an active rebase");
        };
        assert!(status.done.is_empty());
        assert_eq!(status.remaining.len(), 1);
    }

    /// Regression: `trim_start_matches` strips the prefix repeatedly, so a
    /// branch whose own name starts with `refs/heads/` lost part of its name.
    #[test]
    fn rebase_status_strips_only_the_ref_namespace_from_head_name() {
        let r = linear("rebase-status-head-name");
        let c2 = r.sha_of("c2");
        let c3 = r.sha_of("c3");
        let rel = r.out(&["rev-parse", "--git-path", "rebase-merge"]);
        let rebase_dir = r.dir.join(rel.trim());
        std::fs::create_dir_all(&rebase_dir).unwrap();
        std::fs::write(rebase_dir.join("onto"), format!("{c2}\n")).unwrap();
        std::fs::write(
            rebase_dir.join("git-rebase-todo"),
            format!("pick {c3} c3\n"),
        )
        .unwrap();
        for (head_name, expected) in [
            ("refs/heads/main\n", "main"),
            ("refs/heads/refs/heads/odd\n", "refs/heads/odd"),
            ("detached HEAD\n", "detached HEAD"),
        ] {
            std::fs::write(rebase_dir.join("head-name"), head_name).unwrap();
            let RebaseState::Running(status) = CliGit.rebase_status(&r.loc()).unwrap() else {
                panic!("rebase markers indicate an active rebase");
            };
            assert_eq!(status.head_name, expected);
        }
    }

    #[test]
    fn rebase_status_reports_an_apply_backend_rebase_as_an_error() {
        let r = repo("rebase-status-apply-backend");
        let rebase_apply = r.dir.join(".git/rebase-apply");
        std::fs::create_dir_all(&rebase_apply).unwrap();
        std::fs::write(rebase_apply.join("onto"), "abc\n").unwrap();
        std::fs::write(rebase_apply.join("rebasing"), "").unwrap();

        let error = CliGit
            .rebase_status(&r.loc())
            .expect_err("an apply-backend rebase is in progress");
        assert!(format!("{error:#}").contains("rebase-apply"));
    }

    #[test]
    fn rebase_status_reports_git_am_in_progress_as_an_error() {
        let r = repo("rebase-status-git-am");
        let rebase_apply = r.dir.join(".git/rebase-apply");
        std::fs::create_dir_all(&rebase_apply).unwrap();
        std::fs::write(rebase_apply.join("applying"), "").unwrap();
        std::fs::write(rebase_apply.join("next"), "1\n").unwrap();
        std::fs::write(rebase_apply.join("last"), "1\n").unwrap();

        let error = CliGit
            .rebase_status(&r.loc())
            .expect_err("git am is in progress");
        assert!(format!("{error:#}").contains("rebase-apply"));
    }

    #[test]
    fn classify_does_not_report_done_when_git_am_state_is_present() {
        let r = repo("classify-git-am-state");
        let rebase_apply = r.dir.join(".git/rebase-apply");
        std::fs::create_dir_all(&rebase_apply).unwrap();
        std::fs::write(rebase_apply.join("applying"), "").unwrap();

        let error = classify(&r.loc(), Ok(String::new()))
            .expect_err("unrelated sequencer state must not be reported as Done");
        let message = format!("{error:#}");
        assert!(message.contains("rebase-apply/applying"), "{message}");
        assert!(message.contains("inspect the Git state"), "{message}");
    }

    #[test]
    fn classify_does_not_report_done_when_apply_backend_rebase_state_is_present() {
        let r = repo("classify-apply-backend-state");
        let rebase_apply = r.dir.join(".git/rebase-apply");
        std::fs::create_dir_all(&rebase_apply).unwrap();
        std::fs::write(rebase_apply.join("onto"), "abc\n").unwrap();

        let error = classify(&r.loc(), Ok(String::new()))
            .expect_err("apply-backend rebase state must not be reported as Done");
        let message = format!("{error:#}");
        assert!(message.contains("rebase-apply/onto"), "{message}");
        assert!(message.contains("inspect the Git state"), "{message}");
    }

    #[test]
    fn classify_success_with_missing_pause_files_is_uncertain() {
        let r = repo("classify-success-missing-pause-files");
        let rebase_merge = r.dir.join(".git/rebase-merge");
        std::fs::create_dir_all(&rebase_merge).unwrap();
        std::fs::write(rebase_merge.join("onto"), "0".repeat(40)).unwrap();

        let error = classify(&r.loc(), Ok(String::new()))
            .expect_err("an onto marker alone does not prove a paused rebase");

        let message = format!("{error:#}");
        assert!(message.contains("uncertain"), "{message}");
        assert!(message.contains("manual"), "{message}");
    }

    #[test]
    fn classify_failure_without_proven_stop_is_uncertain() {
        let r = repo("classify-failure-without-stop");
        r.commit_file("initial.txt", "initial\n", "initial");
        let rebase_merge = r.dir.join(".git/rebase-merge");
        std::fs::create_dir_all(&rebase_merge).unwrap();
        std::fs::write(rebase_merge.join("onto"), r.head()).unwrap();
        std::fs::write(rebase_merge.join("head-name"), "refs/heads/main\n").unwrap();
        std::fs::write(rebase_merge.join("done"), "pick deadbeef initial\n").unwrap();
        std::fs::write(rebase_merge.join("git-rebase-todo"), "").unwrap();

        let error = classify(&r.loc(), Err(anyhow!("simulated git failure")))
            .expect_err("an unsuccessful command without conflicts or stopped-sha is uncertain");

        let message = format!("{error:#}");
        assert!(message.contains("uncertain"), "{message}");
        assert!(message.contains("stopped-sha"), "{message}");
    }

    #[test]
    fn classify_refuses_coexisting_interactive_and_apply_sequencers() {
        let r = repo("classify-coexisting-sequencers");
        let rebase_merge = r.dir.join(".git/rebase-merge");
        let rebase_apply = r.dir.join(".git/rebase-apply");
        std::fs::create_dir_all(&rebase_merge).unwrap();
        std::fs::create_dir_all(&rebase_apply).unwrap();
        std::fs::write(rebase_merge.join("onto"), "0".repeat(40)).unwrap();
        std::fs::write(rebase_apply.join("onto"), "0".repeat(40)).unwrap();

        let error = classify(&r.loc(), Ok(String::new()))
            .expect_err("coexisting sequencers cannot be classified");

        assert!(format!("{error:#}").contains("rebase-apply/onto"));
    }

    #[test]
    fn rebase_status_with_no_sequencer_state_is_not_running() {
        let r = repo("rebase-status-clean");
        r.commit_file("initial.txt", "initial\n", "initial");
        assert!(matches!(
            CliGit.rebase_status(&r.loc()).unwrap(),
            RebaseState::NotRunning
        ));

        std::fs::create_dir_all(r.dir.join(".git/rebase-apply")).unwrap();
        assert!(matches!(
            CliGit.rebase_status(&r.loc()).unwrap(),
            RebaseState::NotRunning
        ));
    }

    #[test]
    fn unreadable_remote_rebase_marker_is_unknown_not_absence() {
        let r = repo("unreadable-remote-rebase-marker");
        let loc = GitLoc::provider(vec!["env".into()], r.dir.to_string_lossy());
        assert_eq!(
            read_rebase_marker(&loc, "rebase-merge/onto").unwrap(),
            None,
            "a missing marker is absent"
        );
        std::fs::create_dir_all(r.dir.join(".git/rebase-merge/onto")).unwrap();
        let error = read_rebase_marker(&loc, "rebase-merge/onto")
            .expect_err("a directory at the marker path is unreadable, not absent");
        assert!(error.to_string().contains("read sequencer marker"));
        assert!(matches!(
            CliGit.rebase_status(&loc).unwrap(),
            RebaseState::Unknown(reason) if reason.contains("read sequencer marker")
        ));
    }

    #[test]
    fn drop_removes_the_commit_and_its_change() {
        let r = linear("drop");
        let c2 = r.sha_of("c2");
        let out = CliGit
            .rebase_retag(&r.loc(), &c2, &[&c2], TodoAction::Drop, &opts())
            .unwrap();
        assert_eq!(out, RebaseOutcome::Done);
        assert_eq!(r.subjects(), ["c4", "c3", "c1"]);
        let t = tree(&r);
        assert!(!t.contains("f2.txt"), "dropped change still in tree: {t}");
        assert!(t.contains("f3.txt") && t.contains("f4.txt"), "{t}");
    }

    #[test]
    fn fixup_folds_into_predecessor_keeping_its_message() {
        let r = linear("fixup");
        let c2 = r.sha_of("c2");
        let c3 = r.sha_of("c3");
        let out = CliGit
            .rebase_retag(&r.loc(), &c2, &[&c3], TodoAction::Fixup, &opts())
            .unwrap();
        assert_eq!(out, RebaseOutcome::Done);
        assert_eq!(r.subjects(), ["c4", "c2", "c1"]);
        let combined = r.sha_of("c2");
        let files = touched(&r, &combined);
        assert!(
            files.contains("f2.txt") && files.contains("f3.txt"),
            "{files}"
        );
        // Fixup keeps the TARGET's message verbatim.
        assert_eq!(r.out(&["log", "--format=%B", "-n1", &combined]), "c2");
        assert!(tree(&r).contains("f3.txt"));
    }

    #[test]
    fn squash_combines_trees_and_messages() {
        let r = linear("squash");
        let c2 = r.sha_of("c2");
        let c3 = r.sha_of("c3");
        let out = CliGit
            .rebase_retag(&r.loc(), &c2, &[&c3], TodoAction::Squash, &opts())
            .unwrap();
        assert_eq!(out, RebaseOutcome::Done);
        assert_eq!(r.subjects(), ["c4", "c2", "c1"]);
        let combined = r.sha_of("c2");
        // GIT_EDITOR=: accepted the default combined message: both subjects.
        let body = r.out(&["log", "--format=%B", "-n1", &combined]);
        assert!(body.contains("c2") && body.contains("c3"), "{body}");
        let files = touched(&r, &combined);
        assert!(
            files.contains("f2.txt") && files.contains("f3.txt"),
            "{files}"
        );
    }

    #[test]
    fn fixup_of_head_folds_into_its_parent() {
        let r = linear("fixup-head-target");
        let c4 = r.sha_of("c4");
        assert_eq!(
            CliGit
                .rebase_retag(&r.loc(), &c4, &[&c4], TodoAction::Fixup, &opts())
                .unwrap(),
            RebaseOutcome::Done
        );
        assert_eq!(r.subjects(), ["c3", "c2", "c1"]);
        let files = touched(&r, &r.sha_of("c3"));
        assert!(
            files.contains("f3.txt") && files.contains("f4.txt"),
            "{files}"
        );
        let rebase_dir = r.out(&["rev-parse", "--git-path", "rebase-merge"]);
        assert!(!r.dir.join(rebase_dir.trim()).exists());
    }

    #[test]
    fn squash_of_head_folds_into_its_parent() {
        let r = linear("squash-head-target");
        let c4 = r.sha_of("c4");
        assert_eq!(
            CliGit
                .rebase_retag(&r.loc(), &c4, &[&c4], TodoAction::Squash, &opts())
                .unwrap(),
            RebaseOutcome::Done
        );
        assert_eq!(r.subjects(), ["c3", "c2", "c1"]);
        let files = touched(&r, &r.sha_of("c3"));
        assert!(
            files.contains("f3.txt") && files.contains("f4.txt"),
            "{files}"
        );
        let rebase_dir = r.out(&["rev-parse", "--git-path", "rebase-merge"]);
        assert!(!r.dir.join(rebase_dir.trim()).exists());
    }

    #[test]
    fn squash_of_root_commit_is_refused_without_touching_the_repo() {
        let r = linear("squash-root-target");
        let c1 = r.sha_of("c1");
        let head = r.head();
        let error = CliGit
            .rebase_retag(&r.loc(), &c1, &[&c1], TodoAction::Squash, &opts())
            .unwrap_err();
        assert!(error.to_string().contains("root commit"), "{error}");
        assert_eq!(r.head(), head);
        let rebase_dir = r.out(&["rev-parse", "--git-path", "rebase-merge"]);
        assert!(!r.dir.join(rebase_dir.trim()).exists());
    }

    #[test]
    fn squash_target_with_merge_parent_is_refused_without_starting_rebase() {
        let r = repo("squash-merge-parent");
        r.commit_file("base.txt", "base\n", "base");
        r.out(&["checkout", "-q", "-b", "topic"]);
        r.commit_file("topic.txt", "topic\n", "topic");
        r.out(&["checkout", "-q", "main"]);
        r.commit_file("main.txt", "main\n", "main");
        r.out(&["merge", "--no-ff", "topic", "-m", "merge"]);
        r.commit_file("child.txt", "child\n", "child");
        let child = r.sha_of("child");
        let head = r.head();

        let error = CliGit
            .rebase_retag(&r.loc(), &child, &[&child], TodoAction::Squash, &opts())
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("merge commits cannot be rebased here")
        );
        assert_eq!(r.head(), head);
        let rebase_dir = r.out(&["rev-parse", "--git-path", "rebase-merge"]);
        assert!(!r.dir.join(rebase_dir.trim()).exists());
    }

    #[test]
    fn todo_starting_with_squash_is_refused_before_git_runs() {
        let r = linear("squash-first-todo");
        let c2 = r.sha_of("c2");
        let c3 = r.sha_of("c3");
        let c4 = r.sha_of("c4");
        let base = base_for(&r.loc(), &c3).unwrap();
        let todo = parse_todo(&format!("squash {c3} c3\npick {c4} c4\n"));
        let head = r.head();

        let error = CliGit
            .rebase_interactive(&r.loc(), &base, &todo, &opts())
            .unwrap_err();
        assert!(error.to_string().contains("first commit"), "{error}");
        assert_eq!(r.head(), head);
        assert_eq!(r.sha_of("c2"), c2);
        let rebase_dir = r.out(&["rev-parse", "--git-path", "rebase-merge"]);
        assert!(!r.dir.join(rebase_dir.trim()).exists());
    }

    #[test]
    fn move_up_swaps_order_without_changing_the_tree() {
        let r = linear("move");
        let old_head = r.head();
        let c3 = r.sha_of("c3");
        let out = CliGit.rebase_move(&r.loc(), &c3, true, &opts()).unwrap();
        assert_eq!(out, RebaseOutcome::Done);
        assert_eq!(r.subjects(), ["c4", "c2", "c3", "c1"]);
        // Same end-state tree, only the history order changed.
        assert_eq!(r.out(&["diff", "--stat", &old_head, "HEAD"]), "");
    }

    #[test]
    fn reword_changes_the_message_and_preserves_staged_changes() {
        let r = linear("reword");
        let old_head = r.head();
        std::fs::write(r.dir.join("junk.txt"), "junk\n").unwrap();
        git_in(&r.dir, &["add", "junk.txt"]);

        // Non-HEAD reword: staged-but-unrelated changes survive, still
        // staged-only, and are NOT swept into the rewritten commit.
        let c2 = r.sha_of("c2");
        CliGit
            .reword(&r.loc(), &c2, "c2 reworded", &opts())
            .unwrap();
        assert_eq!(r.subjects(), ["c4", "c3", "c2 reworded", "c1"]);
        assert_eq!(r.out(&["status", "--porcelain"]), "A  junk.txt");
        let files = touched(&r, &r.sha_of("c2 reworded"));
        assert!(!files.contains("junk.txt"), "staged file swept in: {files}");
        assert_eq!(r.out(&["diff", "--stat", &old_head, "HEAD"]), "");

        // HEAD reword amends in place; `--only` keeps the junk out.
        let head = r.head();
        CliGit
            .reword(&r.loc(), &head, "c4 reworded", &opts())
            .unwrap();
        assert_eq!(r.subjects()[0], "c4 reworded");
        assert_eq!(r.out(&["status", "--porcelain"]), "A  junk.txt");
        let files = touched(&r, "HEAD");
        assert!(!files.contains("junk.txt"), "staged file swept in: {files}");
    }

    #[test]
    fn amend_author_date_targets_exact_sha_and_preserves_staged_changes() {
        let r = repo("author-date");
        r.commit_file("f1.txt", "1\n", "c1");
        std::fs::write(r.dir.join("message.txt"), "dup\n\nbody with spaces  \n\n").unwrap();
        std::fs::write(r.dir.join("f2.txt"), "2\n").unwrap();
        git_in(&r.dir, &["add", "f2.txt"]);
        git_in(
            &r.dir,
            &[
                "-c",
                "commit.cleanup=verbatim",
                "commit",
                "-q",
                "-F",
                "message.txt",
            ],
        );
        std::fs::remove_file(r.dir.join("message.txt")).unwrap();
        let older_dup = r.head();
        r.commit_file("f3.txt", "3\n", "c3");
        r.commit_file("f4.txt", "4\n", "dup");
        let old_tree = r.out(&["show", "-s", "--format=%T", &older_dup]);
        let old_message = commit_message(&r, &older_dup);
        let older_date = r.out(&["show", "-s", "--format=%aI", &older_dup]);
        std::fs::write(r.dir.join("f1.txt"), "staged contents\n").unwrap();
        git_in(&r.dir, &["add", "f1.txt"]);
        let staged_patch = r.out_bytes(&["diff", "--cached", "--binary"]);

        CliGit
            .amend_author_date(
                &r.loc(),
                &older_dup,
                Some("Updated Author <updated@example.test>"),
                None,
                &opts(),
            )
            .unwrap();

        assert_eq!(r.subjects(), ["dup", "c3", "dup", "c1"]);
        assert_eq!(r.out_bytes(&["diff", "--cached", "--binary"]), staged_patch);
        let dups = r.out(&["log", "--format=%H%x1f%s"]);
        let dup_shas: Vec<&str> = dups
            .lines()
            .filter_map(|line| {
                let (sha, subject) = line.split_once('\u{1f}')?;
                (subject == "dup").then_some(sha)
            })
            .collect();
        assert_eq!(dup_shas.len(), 2);
        let older_author = r.out(&["show", "-s", "--format=%an%x1f%ae%x1f%aI", dup_shas[1]]);
        assert_eq!(
            older_author,
            format!("Updated Author\u{1f}updated@example.test\u{1f}{older_date}")
        );
        assert_ne!(dup_shas[1], older_dup);
        assert_eq!(r.out(&["show", "-s", "--format=%T", dup_shas[1]]), old_tree);
        assert_eq!(commit_message(&r, dup_shas[1]), old_message);

        CliGit
            .amend_author_date(
                &r.loc(),
                dup_shas[1],
                None,
                Some("2001-02-03T04:05:06+02:00"),
                &opts(),
            )
            .unwrap();
        let dups_after_date = r.out(&["log", "--format=%H%x1f%s"]);
        let older_after_date = dups_after_date
            .lines()
            .filter_map(|line| {
                let (sha, subject) = line.split_once('\u{1f}')?;
                (subject == "dup").then_some(sha)
            })
            .nth(1)
            .unwrap();
        assert_eq!(
            r.out(&["show", "-s", "--format=%aI", older_after_date]),
            "2001-02-03T04:05:06+02:00"
        );
        assert_eq!(
            r.out(&["show", "-s", "--format=%an%x1f%ae", older_after_date]),
            "Updated Author\u{1f}updated@example.test"
        );
        assert_eq!(
            r.out(&["show", "-s", "--format=%T", older_after_date]),
            old_tree
        );
        assert_eq!(commit_message(&r, older_after_date), old_message);

        let head_before = r.head();
        let head_tree = r.out(&["show", "-s", "--format=%T", "HEAD"]);
        let head_message = commit_message(&r, &head_before);
        let previous_date = r.out(&["show", "-s", "--format=%aI", "HEAD"]);
        CliGit
            .amend_author_date(
                &r.loc(),
                &head_before,
                Some("Head Author <head@example.test>"),
                None,
                &opts(),
            )
            .unwrap();
        assert_eq!(
            r.out(&["show", "-s", "--format=%an%x1f%ae", "HEAD"]),
            "Head Author\u{1f}head@example.test"
        );
        assert_eq!(
            r.out(&["show", "-s", "--format=%aI", "HEAD"]),
            previous_date
        );
        assert_eq!(r.out(&["show", "-s", "--format=%T", "HEAD"]), head_tree);
        assert_eq!(commit_message(&r, "HEAD"), head_message);
        assert_eq!(r.out_bytes(&["diff", "--cached", "--binary"]), staged_patch);
    }

    fn commit_message(r: &TestRepo, revision: &str) -> Vec<u8> {
        let commit = r.out_bytes(&["cat-file", "commit", revision]);
        let separator = commit
            .windows(2)
            .position(|window| window == b"\n\n")
            .expect("commit object has a header/message separator");
        commit[separator + 2..].to_vec()
    }

    #[test]
    fn older_author_metadata_rejects_invalid_input_before_parking_changes() {
        let r = linear("author-date-invalid-older");
        let selected = r.sha_of("c2");
        let head = r.head();
        std::fs::write(r.dir.join("staged.txt"), "staged\n").unwrap();
        git_in(&r.dir, &["add", "staged.txt"]);
        let staged_patch = r.out_bytes(&["diff", "--cached", "--binary"]);
        let stashes = r.out_bytes(&["stash", "list", "--format=%H"]);

        for (identity, date) in [
            (Some("Name <first@example.test><second@example.test>"), None),
            (None, Some("1960-01-02T03:04:05Z")),
        ] {
            let error = CliGit
                .amend_author_date(&r.loc(), &selected, identity, date, &opts())
                .unwrap_err();
            assert!(error.to_string().contains("author"), "{error}");
            assert_eq!(r.head(), head);
            assert_eq!(r.out_bytes(&["diff", "--cached", "--binary"]), staged_patch);
            assert_eq!(r.out_bytes(&["stash", "list", "--format=%H"]), stashes);
        }
    }

    #[test]
    fn existing_edit_rebase_is_refused_without_changing_its_state() {
        let r = linear("author-date-existing-rebase");
        let selected = r.sha_of("c2");
        let stop_at = r.head();
        let base = base_for(&r.loc(), &stop_at).unwrap();
        let todo = todo_for(&r.loc(), &base).unwrap();
        let todo = retag(&todo, &[&stop_at], TodoAction::Edit).unwrap();
        assert_eq!(
            CliGit
                .rebase_interactive(&r.loc(), &base, &todo, &opts())
                .unwrap(),
            RebaseOutcome::Paused
        );
        let head = r.head();
        let todo_path = r.dir.join(".git/rebase-merge/git-rebase-todo");
        let live_todo = std::fs::read(&todo_path).unwrap();
        std::fs::write(r.dir.join("staged.txt"), "staged\n").unwrap();
        git_in(&r.dir, &["add", "staged.txt"]);
        let staged_patch = r.out_bytes(&["diff", "--cached", "--binary"]);

        let error = CliGit
            .amend_author_date(
                &r.loc(),
                &selected,
                Some("Someone Else <someone@example.test>"),
                None,
                &opts(),
            )
            .unwrap_err();
        assert!(error.to_string().contains("already in progress"), "{error}");
        assert_eq!(r.head(), head);
        assert_eq!(std::fs::read(todo_path).unwrap(), live_todo);
        assert_eq!(r.out_bytes(&["diff", "--cached", "--binary"]), staged_patch);
        CliGit.rebase_abort(&r.loc()).unwrap();
    }

    /// A paused rebase at an `edit` stop of HEAD (`c4`), as another flow or
    /// the user's own terminal would leave it.
    fn paused_at_head(r: &TestRepo) {
        let stop_at = r.head();
        let base = base_for(&r.loc(), &stop_at).unwrap();
        let todo = todo_for(&r.loc(), &base).unwrap();
        let todo = retag(&todo, &[&stop_at], TodoAction::Edit).unwrap();
        assert_eq!(
            CliGit
                .rebase_interactive(&r.loc(), &base, &todo, &opts())
                .unwrap(),
            RebaseOutcome::Paused
        );
    }

    /// Regression: git refuses a second `rebase -i`, and the exit was then
    /// classified from the FIRST rebase's markers as this one's `Paused`, so
    /// reword amended the commit the other rebase had stopped at and
    /// continued that rebase.
    #[test]
    fn reword_during_a_paused_rebase_leaves_the_stopped_commit_alone() {
        let r = linear("reword-existing-rebase");
        paused_at_head(&r);
        let head = r.head();
        let todo_path = r.dir.join(".git/rebase-merge/git-rebase-todo");
        let live_todo = std::fs::read(&todo_path).unwrap();

        let error = CliGit
            .reword(&r.loc(), &r.sha_of("c2"), "c2 reworded", &opts())
            .unwrap_err();

        assert!(
            format!("{error:#}").contains("already in progress"),
            "{error:#}"
        );
        assert_eq!(r.head(), head, "the stopped commit was rewritten");
        assert_eq!(r.subjects(), ["c4", "c3", "c2", "c1"]);
        assert_eq!(
            std::fs::read(&todo_path).unwrap(),
            live_todo,
            "the other rebase must stay paused, not be continued"
        );
        CliGit.rebase_abort(&r.loc()).unwrap();
    }

    /// Regression: an older-commit reword parks staged changes before the
    /// active-sequencer refusal. The existing rebase keeps its HEAD and todo,
    /// while the index is left clean and the changes stay in the reword stash.
    #[test]
    fn reword_during_paused_rebase_parks_staged_changes_with_recovery() {
        let r = linear("reword-existing-rebase-staged");
        paused_at_head(&r);
        let head = r.head();
        let todo_path = r.dir.join(".git/rebase-merge/git-rebase-todo");
        let live_todo = std::fs::read(&todo_path).unwrap();
        std::fs::write(r.dir.join("staged.txt"), "staged\n").unwrap();
        git_in(&r.dir, &["add", "staged.txt"]);

        let error = CliGit
            .reword(&r.loc(), &r.sha_of("c2"), "c2 reworded", &opts())
            .unwrap_err();

        let message = format!("{error:#}");
        assert!(message.contains("already in progress"), "{message}");
        assert!(message.contains("thegn reword"), "{message}");
        assert_eq!(r.head(), head, "the stopped commit was rewritten");
        assert_eq!(r.subjects(), ["c4", "c3", "c2", "c1"]);
        assert_eq!(
            std::fs::read(&todo_path).unwrap(),
            live_todo,
            "the other rebase must stay paused, not be continued"
        );
        assert!(r.out(&["diff", "--cached"]).is_empty());
        let stashes = r.out(&["stash", "list"]);
        assert!(stashes.contains("thegn reword"), "{stashes}");
        assert!(
            r.out(&["stash", "show", "--name-only", "stash@{0}"])
                .contains("staged.txt")
        );
        CliGit.rebase_abort(&r.loc()).unwrap();
        git_in(&r.dir, &["stash", "pop", "--index", "-q"]);
        assert_eq!(r.out(&["status", "--porcelain"]), "A  staged.txt");
    }

    /// Regression: every todo-driven rewrite reported the other rebase's
    /// pause as its own outcome instead of refusing.
    #[test]
    fn new_interactive_rebase_is_refused_while_another_is_paused() {
        let r = linear("retag-existing-rebase");
        paused_at_head(&r);
        let head = r.head();
        let c2 = r.sha_of("c2");

        for result in [
            CliGit.rebase_retag(&r.loc(), &c2, &[&c2], TodoAction::Edit, &opts()),
            CliGit.rebase_move(&r.loc(), &r.sha_of("c3"), true, &opts()),
        ] {
            let error = result.unwrap_err();
            assert!(
                format!("{error:#}").contains("already in progress"),
                "{error:#}"
            );
        }
        assert_eq!(r.head(), head);
        assert!(r.dir.join(".git/rebase-merge/onto").exists());
        CliGit.rebase_abort(&r.loc()).unwrap();
    }

    /// Regression: the normalized `<seconds> <zone>` form was handed to git
    /// bare, and git only reads a bare number as a Unix timestamp when it has
    /// nine or more digits. Earlier dates (before March 1973) were silently
    /// replaced with the current time.
    #[test]
    fn amend_author_date_accepts_timestamps_below_nine_digits() {
        let r = linear("author-date-early");
        for (date, expected) in [
            ("1971-01-01T00:00:00Z", "31536000 +0000"),
            ("1971-01-01T00:00:00.5Z", "31536000 +0000"),
            ("1970-01-01T00:00:00Z", "0 +0000"),
            ("1973-03-03T15:16:39+05:30", "99999999 +0530"),
        ] {
            CliGit
                .amend_author_date(&r.loc(), &r.head(), None, Some(date), &opts())
                .unwrap();
            assert_eq!(
                r.out(&["show", "-s", "--format=%ad", "--date=raw"]),
                expected
            );
        }
        // An older commit takes the same path through the edit stop.
        let c2 = r.sha_of("c2");
        CliGit
            .amend_author_date(&r.loc(), &c2, None, Some("1972-06-15T12:00:00Z"), &opts())
            .unwrap();
        assert_eq!(
            r.out(&["show", "-s", "--format=%ad", "--date=raw", "HEAD~2"]),
            "77457600 +0000"
        );
    }

    #[test]
    fn parked_author_update_stash_is_restored_by_id_after_stack_moves() {
        let r = linear("author-date-stash-shift");
        std::fs::write(r.dir.join("staged.txt"), "staged contents\n").unwrap();
        git_in(&r.dir, &["add", "staged.txt"]);
        let staged_patch = r.out_bytes(&["diff", "--cached", "--binary"]);
        run_w(
            &r.loc(),
            &[],
            &[
                "stash",
                "push",
                "--staged",
                "--quiet",
                "-m",
                "thegn author update",
            ],
        )
        .unwrap();
        let parked_id = r.out(&["rev-parse", "refs/stash"]);
        std::fs::write(r.dir.join("unrelated.txt"), "unrelated\n").unwrap();
        git_in(&r.dir, &["add", "unrelated.txt"]);
        git_in(&r.dir, &["commit", "-q", "-m", "unrelated stash base"]);
        std::fs::write(r.dir.join("unrelated.txt"), "new unrelated\n").unwrap();
        git_in(
            &r.dir,
            &["stash", "push", "--quiet", "-m", "unrelated stash"],
        );
        let unrelated_id = r.out(&["rev-parse", "refs/stash"]);

        restore_author_update_stash(&r.loc(), &parked_id).unwrap();

        assert_eq!(r.out_bytes(&["diff", "--cached", "--binary"]), staged_patch);
        let stashes = r.out(&["stash", "list", "--format=%H %s"]);
        assert!(stashes.contains("unrelated stash"), "{stashes}");
        assert!(stashes.contains(&unrelated_id), "{stashes}");
        assert!(!stashes.contains(&parked_id), "{stashes}");
    }

    #[test]
    fn malformed_author_date_is_rejected_before_mutation() {
        let r = linear("author-date-invalid");
        let head = r.head();
        let author = r.out(&["show", "-s", "--format=%an%x1f%ae%x1f%aI", "HEAD"]);
        let error = CliGit
            .amend_author_date(&r.loc(), &head, None, Some("not a date"), &opts())
            .unwrap_err();
        assert!(error.to_string().contains("RFC3339"), "{error}");
        assert_eq!(r.head(), head);
        assert_eq!(
            r.out(&["show", "-s", "--format=%an%x1f%ae%x1f%aI", "HEAD"]),
            author
        );
    }

    #[test]
    fn amend_old_commit_targets_by_sha_not_subject() {
        let r = repo("amend");
        r.commit_file("f1.txt", "1\n", "c1");
        r.commit_file("f2.txt", "2\n", "dup");
        let older_dup = r.head();
        r.commit_file("f3.txt", "3\n", "c3");
        r.commit_file("f4.txt", "4\n", "dup");

        // Nothing staged → refused before anything happens.
        let err = CliGit
            .amend_old_commit(&r.loc(), &older_dup, &opts())
            .unwrap_err();
        assert!(err.to_string().contains("nothing staged"), "{err}");

        std::fs::write(r.dir.join("amend.txt"), "amended\n").unwrap();
        git_in(&r.dir, &["add", "amend.txt"]);
        let out = CliGit
            .amend_old_commit(&r.loc(), &older_dup, &opts())
            .unwrap();
        assert_eq!(out, RebaseOutcome::Done);
        // The fixup! commit folded away; both "dup" subjects survive.
        assert_eq!(r.subjects(), ["dup", "c3", "dup", "c1"]);
        // sha-addressed placement: the OLDER dup gained the change (subject
        // matching — autosquash semantics — would have hit the newer one).
        let log = r.out(&["log", "--format=%H %s"]);
        let dups: Vec<&str> = log
            .lines()
            .filter(|l| l.ends_with(" dup"))
            .map(|l| l.split(' ').next().unwrap())
            .collect();
        assert_eq!(dups.len(), 2);
        let (newer, older) = (dups[0], dups[1]);
        let older_files = touched(&r, older);
        assert!(older_files.contains("amend.txt"), "{older_files}");
        assert!(older_files.contains("f2.txt"), "{older_files}");
        assert!(
            !touched(&r, newer).contains("amend.txt"),
            "newer dup gained the amend"
        );
        assert_eq!(r.out(&["status", "--porcelain"]), "");
    }

    #[test]
    fn amend_old_commit_that_cannot_start_leaves_no_fixup_commit() {
        let r = linear("amend-dirty");
        let head = r.head();
        std::fs::write(r.dir.join("amend.txt"), "amended\n").unwrap();
        git_in(&r.dir, &["add", "amend.txt"]);
        // An unstaged edit makes `git rebase -i` refuse to start.
        std::fs::write(r.dir.join("f1.txt"), "dirty\n").unwrap();

        let err = CliGit
            .amend_old_commit(&r.loc(), &r.sha_of("c2"), &opts())
            .unwrap_err();

        assert!(format!("{err:#}").contains("undone"), "{err:#}");
        assert_eq!(r.head(), head, "the fixup! commit must not be stranded");
        assert_eq!(r.subjects(), ["c4", "c3", "c2", "c1"]);
        let status = r.out(&["status", "--porcelain"]);
        assert!(status.lines().any(|l| l == "A  amend.txt"), "{status}");
        assert!(status.lines().any(|l| l == " M f1.txt"), "{status}");
    }

    #[test]
    fn amend_rollback_preserves_a_branch_tip_advanced_by_another_writer() {
        let r = linear("amend-rollback-cas");
        std::fs::write(r.dir.join("amend.txt"), "amended\n").unwrap();
        git_in(&r.dir, &["add", "amend.txt"]);
        std::fs::write(r.dir.join("f1.txt"), "dirty\n").unwrap();
        AMEND_ROLLBACK_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(|loc| {
                git_in(
                    std::path::Path::new(&loc.path()),
                    &["commit", "--allow-empty", "-m", "writer"],
                );
            }));
        });

        let error = CliGit
            .amend_old_commit(&r.loc(), &r.sha_of("c2"), &opts())
            .unwrap_err();
        AMEND_ROLLBACK_HOOK.with(|hook| *hook.borrow_mut() = None);

        assert!(format!("{error:#}").contains("left untouched"), "{error:#}");
        assert_eq!(r.out(&["log", "-1", "--format=%s"]).trim(), "writer");
    }

    #[test]
    fn amend_old_commit_refuses_merge_owned_index_without_consuming_merge_state() {
        let r = linear("amend-merge-index");
        let main = r.out(&["rev-parse", "--abbrev-ref", "HEAD"]);
        git_in(&r.dir, &["checkout", "-q", "-b", "merge-side"]);
        r.commit_file("merge.txt", "merge\n", "side");
        git_in(&r.dir, &["checkout", "-q", &main]);
        git_in(
            &r.dir,
            &["merge", "-q", "--no-commit", "--no-ff", "merge-side"],
        );
        let head = r.head();
        let index = r.out(&["diff", "--cached"]);

        let error = CliGit
            .amend_old_commit(&r.loc(), &r.sha_of("c2"), &opts())
            .unwrap_err();

        assert!(format!("{error:#}").contains("MERGE_HEAD"), "{error:#}");
        assert_eq!(r.head(), head);
        assert_eq!(r.out(&["diff", "--cached"]), index);
        assert!(r.dir.join(".git/MERGE_HEAD").exists());
    }

    #[test]
    fn reword_failing_at_the_edit_stop_keeps_staged_changes_parked() {
        let r = linear("reword-fail");
        std::fs::write(r.dir.join("junk.txt"), "junk\n").unwrap();
        git_in(&r.dir, &["add", "junk.txt"]);

        // An empty message makes the amend at the `edit` stop fail while the
        // rebase is still paused.
        let c2 = r.sha_of("c2");
        assert!(CliGit.reword(&r.loc(), &c2, "", &opts()).is_err());

        let stashes = r.out(&["stash", "list"]);
        assert!(
            stashes.contains("thegn reword"),
            "stash was popped: {stashes}"
        );
        git_in(&r.dir, &["rebase", "--abort"]);
        git_in(&r.dir, &["stash", "pop", "--index", "-q"]);
        assert_eq!(r.out(&["status", "--porcelain"]), "A  junk.txt");
    }

    #[test]
    fn reword_leaves_staged_changes_parked_during_apply_backend_rebase() {
        let r = linear("reword-apply-backend");
        std::fs::write(r.dir.join("parked.txt"), "parked\n").unwrap();
        git_in(&r.dir, &["add", "parked.txt"]);
        let apply = r.dir.join(".git/rebase-apply");
        std::fs::create_dir_all(&apply).unwrap();
        std::fs::write(apply.join("onto"), "base\n").unwrap();
        std::fs::write(apply.join("rebasing"), "").unwrap();

        let error = CliGit
            .reword(&r.loc(), &r.sha_of("c2"), "renamed", &opts())
            .unwrap_err();

        assert!(format!("{error:#}").contains("thegn reword"), "{error:#}");
        assert!(r.out(&["stash", "list"]).contains("thegn reword"));
        assert!(r.out(&["diff", "--cached"]).is_empty());
        assert!(apply.join("onto").exists());
    }

    #[test]
    fn conflict_status_abort_roundtrip() {
        let r = conflicting("conflict");
        let old_head = r.head();
        let c2 = r.sha_of("c2");
        // Dropping c2 forces c3 (a rewrite of c2's line) onto c1 → conflict.
        let out = CliGit
            .rebase_retag(&r.loc(), &c2, &[&c2], TodoAction::Drop, &opts())
            .unwrap();
        assert_eq!(out, RebaseOutcome::Conflict);

        let RebaseState::Running(st) = CliGit.rebase_status(&r.loc()).unwrap() else {
            panic!("mid-rebase status");
        };
        assert_eq!(st.paused, PauseReason::Conflict);
        assert_eq!(st.head_name, "main");
        assert!(st.stopped_sha.is_some());
        assert!(!st.done.is_empty(), "done: {:?}", st.done);
        assert!(
            st.remaining.iter().any(|e| e.subject == "c4"),
            "remaining: {:?}",
            st.remaining
        );

        let merge = CliGit.merge_state(&r.loc()).unwrap().expect("merge state");
        assert_eq!(merge.kind, MergeKind::Rebase);

        CliGit.rebase_abort(&r.loc()).unwrap();
        assert_eq!(r.head(), old_head, "abort must restore the exact HEAD");
        assert!(matches!(
            CliGit.rebase_status(&r.loc()).unwrap(),
            RebaseState::NotRunning
        ));
        assert!(CliGit.merge_state(&r.loc()).unwrap().is_none());
    }

    #[test]
    fn conflict_resolve_continue_completes() {
        let r = conflicting("resolve");
        let c2 = r.sha_of("c2");
        let out = CliGit
            .rebase_retag(&r.loc(), &c2, &[&c2], TodoAction::Drop, &opts())
            .unwrap();
        assert_eq!(out, RebaseOutcome::Conflict);

        std::fs::write(r.dir.join("f.txt"), "three\n").unwrap();
        git_in(&r.dir, &["add", "f.txt"]);
        let out = CliGit.rebase_continue(&r.loc()).unwrap();
        assert_eq!(out, RebaseOutcome::Done);
        assert_eq!(r.subjects(), ["c4", "c3", "c1"]);
        assert_eq!(
            std::fs::read_to_string(r.dir.join("f.txt")).unwrap(),
            "three\n"
        );
        assert_eq!(r.out(&["status", "--porcelain"]), "");
    }

    #[test]
    fn edit_pause_supports_rewriting_the_pending_todo() {
        let r = linear("edit");
        let c2 = r.sha_of("c2");
        let out = CliGit
            .rebase_retag(&r.loc(), &c2, &[&c2], TodoAction::Edit, &opts())
            .unwrap();
        assert_eq!(out, RebaseOutcome::Paused);

        let RebaseState::Running(st) = CliGit.rebase_status(&r.loc()).unwrap() else {
            panic!("paused status");
        };
        assert_eq!(st.paused, PauseReason::Edit);
        let picks: Vec<&str> = st.remaining.iter().map(|e| e.subject.as_str()).collect();
        assert_eq!(picks, ["c3", "c4"]);

        // Drop pending c3 mid-flight, then finish.
        let kept: Vec<TodoEntry> = st
            .remaining
            .iter()
            .filter(|e| e.subject != "c3")
            .cloned()
            .collect();
        CliGit.rewrite_pending_todo(&r.loc(), &kept).unwrap();
        let out = CliGit.rebase_continue(&r.loc()).unwrap();
        assert_eq!(out, RebaseOutcome::Done);
        assert_eq!(r.subjects(), ["c4", "c2", "c1"]);
        assert!(!tree(&r).contains("f3.txt"));

        // Outside a rebase the live-todo rewrite is refused.
        let err = CliGit.rewrite_pending_todo(&r.loc(), &kept).unwrap_err();
        assert!(err.to_string().contains("no interactive rebase"), "{err}");
    }

    #[test]
    fn unreadable_pending_todo_is_not_reported_as_no_rebase() {
        let r = linear("edit-unreadable-todo");
        let c2 = r.sha_of("c2");
        let out = CliGit
            .rebase_retag(&r.loc(), &c2, &[&c2], TodoAction::Edit, &opts())
            .unwrap();
        assert_eq!(out, RebaseOutcome::Paused);

        let todo_path = r.dir.join(".git/rebase-merge/git-rebase-todo");
        std::fs::remove_file(&todo_path).unwrap();
        std::fs::create_dir(&todo_path).unwrap();
        let todo = Vec::new();

        let error = CliGit
            .rewrite_pending_todo(&r.loc(), &todo)
            .expect_err("unreadable todo must fail");
        assert!(
            !error.to_string().contains("no interactive rebase"),
            "{error}"
        );
        let error = CliGit
            .rewrite_pending_todo_checked(&r.loc(), &todo, &todo)
            .expect_err("unreadable todo must fail");
        assert!(
            !error.to_string().contains("no interactive rebase"),
            "{error}"
        );
    }

    #[test]
    fn checked_rewrite_refuses_a_stale_baseline_and_accepts_a_fresh_one() {
        let r = linear("edit-checked");
        let c2 = r.sha_of("c2");
        let out = CliGit
            .rebase_retag(&r.loc(), &c2, &[&c2], TodoAction::Edit, &opts())
            .unwrap();
        assert_eq!(out, RebaseOutcome::Paused);
        let RebaseState::Running(st) = CliGit.rebase_status(&r.loc()).unwrap() else {
            panic!("paused status");
        };
        let baseline = st.remaining.clone();

        // Someone edits the live todo from another terminal mid-pause…
        let externally_edited: Vec<TodoEntry> = baseline
            .iter()
            .filter(|e| e.subject != "c4")
            .cloned()
            .collect();
        CliGit
            .rewrite_pending_todo(&r.loc(), &externally_edited)
            .unwrap();

        // …so a rewrite from the now-stale editor is refused, clobbering
        // nothing.
        let kept: Vec<TodoEntry> = baseline
            .iter()
            .filter(|e| e.subject != "c3")
            .cloned()
            .collect();
        let err = CliGit
            .rewrite_pending_todo_checked(&r.loc(), &kept, &baseline)
            .unwrap_err();
        assert!(err.to_string().contains("changed on disk"), "{err}");
        let RebaseState::Running(st) = CliGit.rebase_status(&r.loc()).unwrap() else {
            panic!("paused status after external edit");
        };
        assert_eq!(st.remaining, externally_edited, "external edit survived");

        // Re-reading the live todo makes the rewrite valid again (and the
        // parsed-entry comparison shrugs off git's regenerated comments).
        let fresh = st.remaining;
        let kept: Vec<TodoEntry> = fresh
            .iter()
            .filter(|e| e.subject != "c3")
            .cloned()
            .collect();
        CliGit
            .rewrite_pending_todo_checked(&r.loc(), &kept, &fresh)
            .unwrap();
        let out = CliGit.rebase_continue(&r.loc()).unwrap();
        assert_eq!(out, RebaseOutcome::Done);
        assert_eq!(
            r.subjects(),
            ["c2", "c1"],
            "c3 dropped + c4 dropped externally"
        );
    }

    #[test]
    fn checked_rewrite_requires_mutation_lock_and_releases_it_after_publish() {
        let r = linear("edit-lock");
        let c2 = r.sha_of("c2");
        let out = CliGit
            .rebase_retag(&r.loc(), &c2, &[&c2], TodoAction::Edit, &opts())
            .unwrap();
        assert_eq!(out, RebaseOutcome::Paused);
        let RebaseState::Running(status) = CliGit.rebase_status(&r.loc()).unwrap() else {
            panic!("paused status");
        };
        let baseline = status.remaining;
        let kept: Vec<TodoEntry> = baseline
            .iter()
            .filter(|entry| entry.subject != "c3")
            .cloned()
            .collect();
        let todo_path = r.dir.join(".git/rebase-merge/git-rebase-todo");
        let before = std::fs::read(&todo_path).unwrap();
        let held = thegn_core::util::try_lock_git_mutations(&r.dir).unwrap();
        let loc = r.loc();
        let baseline_for_worker = baseline.clone();
        let kept_for_worker = kept.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = rewrite_live_todo_within(
                &loc,
                &kept_for_worker,
                Some(&baseline_for_worker),
                Duration::from_millis(200),
            )
            .map_err(|error| error.to_string());
            sender.send(result).unwrap();
        });
        let error = receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("bounded mutation-lock wait must return promptly")
            .expect_err("rewrite must refuse while another thegn writer holds the lock");
        assert!(error.contains("mutation lock"), "{error}");
        worker.join().unwrap();
        assert_eq!(std::fs::read(&todo_path).unwrap(), before);
        drop(held);

        rewrite_live_todo_within(&r.loc(), &kept, Some(&baseline), Duration::from_millis(200))
            .unwrap();
        assert_ne!(std::fs::read(&todo_path).unwrap(), before);
        assert_eq!(
            CliGit.rebase_continue(&r.loc()).unwrap(),
            RebaseOutcome::Done
        );
    }

    #[test]
    fn range_with_merge_commit_is_refused() {
        let r = repo("merge");
        r.commit_file("f1.txt", "1\n", "c1");
        r.commit_file("f2.txt", "2\n", "c2");
        git_in(&r.dir, &["checkout", "-q", "-b", "side", "HEAD~1"]);
        r.commit_file("g1.txt", "g\n", "s1");
        git_in(&r.dir, &["checkout", "-q", "main"]);
        git_in(&r.dir, &["merge", "-q", "--no-ff", "--no-edit", "side"]);

        let c2 = r.sha_of("c2");
        let err = CliGit
            .rebase_retag(&r.loc(), &c2, &[&c2], TodoAction::Drop, &opts())
            .unwrap_err();
        assert!(err.to_string().contains("merge"), "{err}");
        // Nothing was started.
        assert!(matches!(
            CliGit.rebase_status(&r.loc()).unwrap(),
            RebaseState::NotRunning
        ));
    }

    #[test]
    fn rebase_onto_replays_only_commits_after_marked_base() {
        let r = repo("onto");
        r.commit_file("base.txt", "0\n", "c0");
        git_in(&r.dir, &["checkout", "-q", "-b", "develop"]);
        r.commit_file("d1.txt", "d\n", "d1");
        git_in(&r.dir, &["checkout", "-q", "-b", "feat"]);
        r.commit_file("fa.txt", "a\n", "f1");
        r.commit_file("fb.txt", "b\n", "f2");
        let d1 = r.sha_of("d1");
        git_in(&r.dir, &["checkout", "-q", "main"]);
        r.commit_file("m1.txt", "m\n", "m1");
        git_in(&r.dir, &["checkout", "-q", "feat"]);

        let out = CliGit.rebase_onto(&r.loc(), "main", &d1, &opts()).unwrap();
        assert_eq!(out, RebaseOutcome::Done);
        // f1/f2 replayed onto main; develop's d1 left behind.
        assert_eq!(r.subjects(), ["f2", "f1", "m1", "c0"]);
        let t = tree(&r);
        assert!(t.contains("m1.txt") && !t.contains("d1.txt"), "{t}");
    }

    /// Regression (THE-3434): an operand beginning with `-` must be refused,
    /// not handed to `git rebase` where it parses as an option.
    #[test]
    fn rebase_onto_and_branch_refuse_option_shaped_operands() {
        let r = repo("onto-options");
        r.commit_file("base.txt", "0\n", "c0");
        git_in(&r.dir, &["checkout", "-q", "-b", "feat"]);
        r.commit_file("fa.txt", "a\n", "f1");
        git_in(&r.dir, &["checkout", "-q", "main"]);
        r.commit_file("m1.txt", "m\n", "m1");
        git_in(&r.dir, &["checkout", "-q", "feat"]);
        git_in(&r.dir, &["branch", "-q", "--set-upstream-to", "main"]);
        let head = r.head();
        let evil = "--exec=touch pwned";

        assert!(
            op::revision(evil).is_err(),
            "branch operand must be rejected"
        );
        let error = CliGit.rebase_branch(&r.loc(), evil, &opts()).unwrap_err();
        assert!(error.to_string().contains("invalid revision"), "{error}");
        assert!(op::revision(evil).is_err(), "marked base must be rejected");
        let error = CliGit
            .rebase_onto(&r.loc(), "main", evil, &opts())
            .unwrap_err();
        assert!(error.to_string().contains("invalid revision"), "{error}");
        assert!(op::revision(evil).is_err(), "target must be rejected");
        let error = CliGit
            .rebase_onto(&r.loc(), evil, "main", &opts())
            .unwrap_err();
        assert!(error.to_string().contains("invalid revision"), "{error}");
        assert!(!r.dir.join("pwned").exists(), "--exec ran");
        assert_eq!(r.head(), head, "nothing was rebased");
    }

    /// Regression (THE-3434): a symbolic revision naming HEAD rewords in
    /// place instead of going down the rebase path.
    #[test]
    fn reword_recognises_a_symbolic_head_revision() {
        let r = linear("reword-symbolic");
        CliGit
            .reword(&r.loc(), "HEAD", "c4 reworded", &opts())
            .unwrap();
        assert_eq!(r.subjects(), ["c4 reworded", "c3", "c2", "c1"]);
        CliGit
            .reword(&r.loc(), "HEAD~2", "c2 reworded", &opts())
            .unwrap();
        assert_eq!(r.subjects(), ["c4 reworded", "c3", "c2 reworded", "c1"]);
    }

    /// Regression (THE-3434): a failing staged check is an error, not a
    /// guess. A corrupt index makes `git diff --cached` exit 128.
    #[test]
    fn staged_check_failure_is_an_error_for_amend_and_reword() {
        let r = linear("staged-check-fails");
        let c2 = r.sha_of("c2");
        std::fs::write(r.dir.join(".git/index"), b"not an index").unwrap();

        let err = CliGit.amend_old_commit(&r.loc(), &c2, &opts()).unwrap_err();
        assert!(
            format!("{err:#}").contains("could not tell whether anything is staged"),
            "{err:#}"
        );
        let err = CliGit
            .reword(&r.loc(), &c2, "c2 reworded", &opts())
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("could not tell whether anything is staged"),
            "{err:#}"
        );
    }

    #[test]
    fn staged_from_diff_status_maps_exit_codes() {
        assert!(!staged_from_diff_status(0).unwrap());
        assert!(staged_from_diff_status(1).unwrap());
        assert!(staged_from_diff_status(128).is_err());
        assert!(staged_from_diff_status(-1).is_err());
    }

    #[test]
    fn allow_empty_commit_survives_rewrite() {
        let r = repo("empty");
        r.commit_file("f1.txt", "1\n", "c1");
        r.commit_file("f2.txt", "2\n", "c2");
        git_in(&r.dir, &["commit", "--allow-empty", "-q", "-m", "empty"]);
        r.commit_file("f4.txt", "4\n", "c4");

        let c2 = r.sha_of("c2");
        let out = CliGit
            .rebase_retag(&r.loc(), &c2, &[&c2], TodoAction::Drop, &opts())
            .unwrap();
        assert_eq!(out, RebaseOutcome::Done);
        // --empty=keep: the empty commit replays instead of pausing the run.
        assert_eq!(r.subjects(), ["c4", "empty", "c1"]);
        assert_eq!(touched(&r, &r.sha_of("empty")), "");
    }

    #[test]
    fn local_todo_rewrites_refuse_a_symlink_without_touching_its_target() {
        let r = linear("edit-symlink-todo");
        let c2 = r.sha_of("c2");
        assert_eq!(
            CliGit
                .rebase_retag(&r.loc(), &c2, &[&c2], TodoAction::Edit, &opts())
                .unwrap(),
            RebaseOutcome::Paused
        );
        let RebaseState::Running(status) = CliGit.rebase_status(&r.loc()).unwrap() else {
            panic!("paused status");
        };
        let baseline = status.remaining;
        let todo_path = r.dir.join(".git/rebase-merge/git-rebase-todo");
        let outside = r.dir.join("outside-todo");
        std::fs::rename(&todo_path, &outside).unwrap();
        match thegn_core::fsperm::create_symlink(&outside, &todo_path, false) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                return;
            }
            Err(error) => panic!("create todo symlink: {error}"),
        }
        let original = std::fs::read(&outside).unwrap();
        let edited: Vec<TodoEntry> = baseline
            .iter()
            .filter(|entry| entry.subject != "c3")
            .cloned()
            .collect();

        assert!(CliGit.rewrite_pending_todo(&r.loc(), &edited).is_err());
        assert!(
            CliGit
                .rewrite_pending_todo_checked(&r.loc(), &edited, &baseline)
                .is_err()
        );
        assert_eq!(std::fs::read(&outside).unwrap(), original);
    }

    #[test]
    fn remote_todo_rewrite_refuses_a_symlink_without_touching_its_target() {
        if !flock_available() {
            return;
        }
        let r = linear("edit-remote-symlink-todo");
        let c2 = r.sha_of("c2");
        assert_eq!(
            CliGit
                .rebase_retag(&r.loc(), &c2, &[&c2], TodoAction::Edit, &opts())
                .unwrap(),
            RebaseOutcome::Paused
        );
        let remote = GitLoc::provider(vec!["env".into()], r.dir.to_string_lossy());
        let todo_path = r.dir.join(".git/rebase-merge/git-rebase-todo");
        let outside = r.dir.join("outside-remote-todo");
        std::fs::rename(&todo_path, &outside).unwrap();
        match thegn_core::fsperm::create_symlink(&outside, &todo_path, false) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                return;
            }
            Err(error) => panic!("create todo symlink: {error}"),
        }
        let original = std::fs::read(&outside).unwrap();
        let RebaseState::Running(status) = CliGit.rebase_status(&remote).unwrap() else {
            panic!("paused remote status");
        };
        let baseline = status.remaining;
        let edited: Vec<TodoEntry> = baseline
            .iter()
            .filter(|entry| entry.subject != "c3")
            .cloned()
            .collect();

        assert!(CliGit.rewrite_pending_todo(&remote, &edited).is_err());
        assert!(
            CliGit
                .rewrite_pending_todo_checked(&remote, &edited, &baseline)
                .is_err()
        );
        assert_eq!(std::fs::read(&outside).unwrap(), original);
    }

    #[test]
    fn checked_provider_todo_rewrite_publishes_when_exact_bytes_match() {
        if !flock_available() {
            return;
        }
        let r = linear("checked-provider-todo-rewrite");
        let c2 = r.sha_of("c2");
        assert_eq!(
            CliGit
                .rebase_retag(&r.loc(), &c2, &[&c2], TodoAction::Edit, &opts())
                .unwrap(),
            RebaseOutcome::Paused
        );
        let provider = GitLoc::provider(vec!["env".into()], r.dir.to_string_lossy());
        let RebaseState::Running(status) = CliGit.rebase_status(&provider).unwrap() else {
            panic!("paused provider status");
        };
        let baseline = status.remaining;
        let edited: Vec<TodoEntry> = baseline
            .iter()
            .filter(|entry| entry.subject != "c3")
            .cloned()
            .collect();

        CliGit
            .rewrite_pending_todo_checked(&provider, &edited, &baseline)
            .unwrap();
        assert_eq!(
            match CliGit.rebase_status(&provider).unwrap() {
                RebaseState::Running(status) => status.remaining,
                other => panic!("expected paused provider status, got {other:?}"),
            },
            edited
        );
    }

    #[test]
    fn checked_local_todo_rewrite_refuses_non_utf8_without_changing_bytes() {
        let r = linear("edit-non-utf8-todo");
        let c2 = r.sha_of("c2");
        assert_eq!(
            CliGit
                .rebase_retag(&r.loc(), &c2, &[&c2], TodoAction::Edit, &opts())
                .unwrap(),
            RebaseOutcome::Paused
        );
        let todo_path = r.dir.join(".git/rebase-merge/git-rebase-todo");
        let mut bytes = std::fs::read(&todo_path).unwrap();
        let subject = bytes
            .windows(b" c3\n".len())
            .position(|window| window == b" c3\n")
            .expect("pending c3 todo subject");
        bytes[subject + 2] = 0xff;
        std::fs::write(&todo_path, &bytes).unwrap();
        let baseline = parse_todo(&String::from_utf8_lossy(&bytes));

        let error = CliGit
            .rewrite_pending_todo_checked(&r.loc(), &baseline, &baseline)
            .expect_err("invalid UTF-8 must not be rewritten lossily");
        assert!(error.to_string().contains("not valid UTF-8"), "{error}");
        assert_eq!(std::fs::read(&todo_path).unwrap(), bytes);
    }

    #[test]
    fn todo_roundtrip_keeps_custom_commands_verbatim() {
        let r = linear("todo-roundtrip-custom");
        let c2 = r.sha_of("c2");
        assert_eq!(
            CliGit
                .rebase_retag(&r.loc(), &c2, &[&c2], TodoAction::Edit, &opts())
                .unwrap(),
            RebaseOutcome::Paused
        );
        let todo_path = r.dir.join(".git/rebase-merge/git-rebase-todo");
        let original = std::fs::read(&todo_path).unwrap();
        let extra =
            b"exec echo hi\nupdate-ref refs/heads/side\nlabel keep-me\nfrobnicate c3 --now\n";
        let bytes = [original.clone(), extra.to_vec()].concat();
        std::fs::write(&todo_path, &bytes).unwrap();
        let baseline = parse_todo(std::str::from_utf8(&bytes).unwrap());

        assert!(
            baseline
                .iter()
                .any(|entry| entry.action == TodoAction::Exec("echo hi".into()))
        );
        assert!(
            baseline
                .iter()
                .any(|entry| entry.action == TodoAction::UpdateRef("refs/heads/side".into()))
        );
        assert!(
            baseline
                .iter()
                .any(|entry| entry.action == TodoAction::Label("keep-me".into()))
        );
        assert!(
            baseline
                .iter()
                .any(|entry| entry.action == TodoAction::Unknown("frobnicate c3 --now".into()))
        );

        let edited: Vec<TodoEntry> = baseline
            .iter()
            .filter(|entry| entry.subject != "c3")
            .cloned()
            .collect();
        CliGit
            .rewrite_pending_todo_checked(&r.loc(), &edited, &baseline)
            .unwrap();

        let text = String::from_utf8(std::fs::read(&todo_path).unwrap()).unwrap();
        let custom_lines = [
            "exec echo hi",
            "update-ref refs/heads/side",
            "label keep-me",
            "frobnicate c3 --now",
        ];
        let positions: Vec<usize> = custom_lines
            .iter()
            .map(|custom| {
                text.lines()
                    .position(|line| line == *custom)
                    .expect("custom todo line is preserved")
            })
            .collect();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(
            !text
                .lines()
                .any(|line| line.starts_with("pick") && line.ends_with(" c3"))
        );
    }

    #[test]
    fn todo_roundtrip_crlf_todo_is_preserved_on_noop() {
        let r = linear("todo-roundtrip-crlf");
        let c2 = r.sha_of("c2");
        assert_eq!(
            CliGit
                .rebase_retag(&r.loc(), &c2, &[&c2], TodoAction::Edit, &opts())
                .unwrap(),
            RebaseOutcome::Paused
        );
        let todo_path = r.dir.join(".git/rebase-merge/git-rebase-todo");
        let original = std::fs::read(&todo_path).unwrap();
        let crlf_text = String::from_utf8(original).unwrap().replace('\n', "\r\n");
        std::fs::write(&todo_path, &crlf_text).unwrap();
        let baseline = parse_todo(&crlf_text);
        assert!(!baseline.is_empty());
        assert!(baseline.iter().all(|entry| !entry.subject.ends_with('\r')));

        CliGit
            .rewrite_pending_todo_checked(&r.loc(), &baseline, &baseline)
            .unwrap();
        let bytes = std::fs::read(&todo_path).unwrap();
        assert_eq!(bytes, crlf_text.as_bytes());
        assert!(bytes.contains(&b'\r'));
        assert_eq!(parse_todo(&String::from_utf8(bytes).unwrap()), baseline);
    }

    #[test]
    fn checked_todo_edit_refuses_comment_only_bytes_it_cannot_preserve() {
        let r = linear("todo-comment-only-change");
        let c2 = r.sha_of("c2");
        assert_eq!(
            CliGit
                .rebase_retag(&r.loc(), &c2, &[&c2], TodoAction::Edit, &opts())
                .unwrap(),
            RebaseOutcome::Paused
        );
        let todo_path = r.dir.join(".git/rebase-merge/git-rebase-todo");
        let original = std::fs::read(&todo_path).unwrap();
        let baseline = parse_todo(std::str::from_utf8(&original).unwrap());
        let changed = [original.as_slice(), b"# user note\n"].concat();
        std::fs::write(&todo_path, &changed).unwrap();
        let edited: Vec<TodoEntry> = baseline
            .iter()
            .filter(|entry| entry.subject != "c3")
            .cloned()
            .collect();

        let error = CliGit
            .rewrite_pending_todo_checked(&r.loc(), &edited, &baseline)
            .expect_err("comment bytes cannot be represented by the parser");

        assert!(format!("{error:#}").contains("cannot be preserved"));
        assert_eq!(std::fs::read(&todo_path).unwrap(), changed);
    }

    #[test]
    fn todo_roundtrip_baseline_that_differs_only_in_a_custom_command_is_stale() {
        let r = linear("todo-roundtrip-stale-custom");
        let c2 = r.sha_of("c2");
        assert_eq!(
            CliGit
                .rebase_retag(&r.loc(), &c2, &[&c2], TodoAction::Edit, &opts())
                .unwrap(),
            RebaseOutcome::Paused
        );
        let todo_path = r.dir.join(".git/rebase-merge/git-rebase-todo");
        let original = std::fs::read(&todo_path).unwrap();
        let baseline_bytes = [original.clone(), b"exec echo one\n".to_vec()].concat();
        std::fs::write(&todo_path, &baseline_bytes).unwrap();
        let baseline = parse_todo(std::str::from_utf8(&baseline_bytes).unwrap());
        let changed_bytes = [original, b"exec echo two\n".to_vec()].concat();
        std::fs::write(&todo_path, &changed_bytes).unwrap();

        let error = CliGit
            .rewrite_pending_todo_checked(&r.loc(), &baseline, &baseline)
            .unwrap_err();
        assert!(error.to_string().contains("changed on disk"), "{error}");
        assert_eq!(std::fs::read(&todo_path).unwrap(), changed_bytes);
    }
}
