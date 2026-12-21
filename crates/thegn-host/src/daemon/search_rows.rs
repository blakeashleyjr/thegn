//! Daemon adapters for the TUI's workspace text-search worker, exposed to
//! remote clients as `search.query` (read) and `search.replace` (git).
//!
//! The caller is a remote client, so every dimension of the work is bounded:
//!
//! - **Concurrency.** At most [`MAX_CONCURRENT_SEARCHES`] searches run at once
//!   (a process-wide semaphore taken before any thread is spawned); a request
//!   past that is refused `unavailable`, never queued.
//! - **Time.** One wall-clock [`SEARCH_DEADLINE`] per request, polled between
//!   files together with the "client went away" flag. The `regex` crate is
//!   automaton-based (linear in the haystack, no backtracking), so a hostile
//!   pattern cannot hang a single file; globs are validated so their own
//!   matcher (recursive) cannot be made exponential.
//! - **Memory and output.** Files over [`MAX_FILE_BYTES`] are skipped; a hit's
//!   line text is clipped to [`PREVIEW_BYTES`]; accumulated hit text is capped;
//!   a regex may record at most 16 capture groups; a query pages at most
//!   [`PAGE_MAX`] rows.
//! - **Reach.** Only worktrees registered with thegn and local to this host;
//!   `.git` is never searched; symlinks are never followed.
//!
//! # `search.replace` is a file-mutation primitive
//!
//! A preview computes every replacement and a `plan_id`: SHA-256 over a
//! domain tag, the canonical worktree, the options (each field length-prefixed),
//! and for every file with a hit its path and the SHA-256 of the exact bytes
//! the hits were computed from. An apply carries that id and the same options;
//! the daemon recomputes the plan from the files as they are NOW and refuses
//! (`failed_precondition`, nothing written) unless the id matches. It then
//! applies through [`crate::search_apply::apply_plan`], which verifies and
//! stages every file before renaming any (see its doc): the plan is applied
//! whole or not at all, up to a rename failing in the instant after staging,
//! which is reported per file. The apply holds the worktree's git-mutation
//! reservation, so it cannot interleave with `git.discard` and friends.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use thegn_core::search_replace::{Edit, Match, SearchMode, SearchSpec, WalkFilter};
use thegn_svc::control::{
    ControlError, ControlResult, SearchApplyFile, SearchQueryReply, SearchQueryReq,
    SearchReplaceReply, SearchReplaceReq, SearchResultRow,
};

use crate::search_worker::{BoundedSearch, search_collect_bounded};

/// Most hits one search keeps, however many pages are asked for.
const HARD_RESULT_CAP: usize = 2_000;
/// Most hits a replacement plan may contain.
const MAX_PLAN_MATCHES: usize = 1_000;
/// Most rows one `search.query` page returns.
const PAGE_MAX: usize = 500;
/// Page size when the client sends 0.
const PAGE_DEFAULT: usize = 100;
/// Longest line text a hit carries.
const PREVIEW_BYTES: usize = 256;
/// Accumulated hit text (clipped lines plus captures) after which a search
/// stops.
const MAX_MATCH_BYTES: usize = 8 * 1024 * 1024;
/// Files larger than this are not searched.
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Longest query pattern.
const MAX_QUERY_BYTES: usize = 4096;
/// Longest replacement template. Small on purpose: a regex template can repeat
/// a capture, and the product of the two is what the daemon renders.
const MAX_REPLACEMENT_BYTES: usize = 8 * 1024;
/// Largest capture text (all groups of one match) a plan will render.
const MAX_MATCH_CAPTURE_BYTES: usize = 4 * 1024;
/// Largest single rendered replacement.
const MAX_RENDERED_BYTES: usize = 64 * 1024;
/// Largest preview body (paths + line text + replacements), which also keeps
/// the reply inside the control wire's 1 MiB frame.
const MAX_PREVIEW_BODY_BYTES: usize = 768 * 1024;
/// Most globs per list, and the longest one.
const MAX_GLOBS: usize = 16;
const MAX_GLOB_BYTES: usize = 256;
/// Most `*` runs in one glob: the matcher is recursive, so cost grows with the
/// number of wildcard groups.
const MAX_GLOB_STARS: usize = 3;
/// One request's wall-clock budget.
pub(crate) const SEARCH_DEADLINE: Duration = Duration::from_secs(20);
/// Searches (query or replace) running at once in this process.
pub(crate) const MAX_CONCURRENT_SEARCHES: usize = 2;

static SEARCH_PERMITS: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(MAX_CONCURRENT_SEARCHES);

/// Take a search slot or refuse. The permit is moved into the blocking task,
/// so the slot is held until the work really ends, even if the client dropped
/// the request in the meantime.
pub(crate) fn acquire() -> ControlResult<tokio::sync::SemaphorePermit<'static>> {
    SEARCH_PERMITS
        .try_acquire()
        .map_err(|_| ControlError::Unavailable(thegn_svc::control::SEARCH_BUSY_MESSAGE.into()))
}

/// Sets the flag when dropped. A search holds one for the lifetime of its
/// request future, so a disconnected client stops the walk at the next file.
pub(crate) struct CancelGuard(pub(crate) std::sync::Arc<std::sync::atomic::AtomicBool>);
impl Drop for CancelGuard {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

fn mode(regex: bool) -> SearchMode {
    if regex {
        SearchMode::Regex
    } else {
        SearchMode::Literal
    }
}

fn filter(includes: &[String], excludes: &[String]) -> WalkFilter {
    WalkFilter {
        include_globs: includes.to_vec(),
        exclude_globs: excludes.to_vec(),
        respect_gitignore: true,
        include_hidden: false,
    }
}

fn spec(query: &str, regex: bool, case_sensitive: bool, whole_word: bool) -> SearchSpec {
    SearchSpec {
        query: query.to_string(),
        mode: mode(regex),
        case_sensitive,
        whole_word,
    }
}

fn bounds(max_results: usize) -> BoundedSearch {
    BoundedSearch {
        max_results,
        max_match_bytes: MAX_MATCH_BYTES,
        max_file_bytes: MAX_FILE_BYTES,
        line_cap: PREVIEW_BYTES,
    }
}

fn invalid(message: impl Into<String>) -> ControlError {
    ControlError::InvalidArgument(message.into())
}

/// A glob list is untrusted input to a recursive matcher and to the path
/// filter: bound its size and refuse anything that names a place outside the
/// worktree (globs match worktree-relative paths, so an absolute or `..` glob
/// can never match, and is refused rather than silently matching nothing).
fn validate_globs(kind: &str, globs: &[String]) -> ControlResult<()> {
    if globs.len() > MAX_GLOBS {
        return Err(invalid(format!(
            "at most {MAX_GLOBS} {kind} globs are allowed"
        )));
    }
    for glob in globs {
        if glob.is_empty() || glob.len() > MAX_GLOB_BYTES || glob.contains('\0') {
            return Err(invalid(format!(
                "{kind} glob must be 1..={MAX_GLOB_BYTES} bytes without NUL"
            )));
        }
        if glob.starts_with('/') || glob.starts_with('\\') || glob.as_bytes().get(1) == Some(&b':')
        {
            return Err(invalid(format!("{kind} glob `{glob}` must be relative")));
        }
        if glob.split(['/', '\\']).any(|segment| segment == "..") {
            return Err(invalid(format!(
                "{kind} glob `{glob}` may not contain `..`"
            )));
        }
        let stars = glob
            .split(|c| c != '*')
            .filter(|run| !run.is_empty())
            .count();
        if stars > MAX_GLOB_STARS {
            return Err(invalid(format!(
                "{kind} glob `{glob}` has more than {MAX_GLOB_STARS} wildcard groups"
            )));
        }
    }
    Ok(())
}

fn validate_query(query: &str, includes: &[String], excludes: &[String]) -> ControlResult<()> {
    if query.is_empty() {
        return Err(invalid("search query is empty"));
    }
    if query.len() > MAX_QUERY_BYTES || query.contains('\0') {
        return Err(invalid(format!(
            "search query must be at most {MAX_QUERY_BYTES} bytes without NUL"
        )));
    }
    validate_globs("include", includes)?;
    validate_globs("exclude", excludes)
}

fn row(m: &Match, worktree: &str, replacement: Option<String>) -> SearchResultRow {
    SearchResultRow {
        path: m.path.clone(),
        line: m.line,
        column: m.byte_start + 1,
        preview: m.line_text.clone(),
        replacement,
        worktree: worktree.to_string(),
    }
}

/// Collect every hit (up to `cap`) of `req` in one worktree. `Ok((rows, hit_a_bound))`.
fn collect_one(
    root: &Path,
    worktree: &str,
    req: &SearchQueryReq,
    cap: usize,
    stop: &dyn Fn() -> bool,
) -> ControlResult<(Vec<SearchResultRow>, bool)> {
    let outcome = search_collect_bounded(
        root,
        &spec(&req.query, req.regex, req.case_sensitive, req.whole_word),
        &filter(&req.include_globs, &req.exclude_globs),
        bounds(cap),
        stop,
    )
    .map_err(ControlError::InvalidArgument)?;
    let rows = outcome
        .matches
        .iter()
        .map(|m| row(m, worktree, None))
        .collect();
    Ok((rows, outcome.truncated))
}

/// Run `req` over `targets` (registered local worktrees: `(root, worktree)`),
/// returning one page. A search interrupted by `stop` (deadline or a client
/// that went away) returns what it found with `truncated` set.
pub(crate) fn query(
    targets: &[(PathBuf, String)],
    req: &SearchQueryReq,
    stop: &dyn Fn() -> bool,
) -> ControlResult<SearchQueryReply> {
    validate_query(&req.query, &req.include_globs, &req.exclude_globs)?;
    let mut rows: Vec<SearchResultRow> = Vec::new();
    let mut truncated = false;
    for (root, worktree) in targets {
        if stop() {
            truncated = true;
            break;
        }
        let want = HARD_RESULT_CAP + 1 - rows.len();
        let (found, bound) = collect_one(root, worktree, req, want, stop)?;
        truncated |= bound;
        rows.extend(found);
        if rows.len() > HARD_RESULT_CAP {
            break;
        }
    }
    truncated |= stop();
    if rows.len() > HARD_RESULT_CAP {
        rows.truncate(HARD_RESULT_CAP);
        truncated = true;
    }
    let limit = if req.limit == 0 {
        PAGE_DEFAULT
    } else {
        req.limit.min(PAGE_MAX)
    };
    let offset = req.offset.min(rows.len());
    let total = rows.len();
    let results: Vec<_> = rows.into_iter().skip(offset).take(limit).collect();
    Ok(SearchQueryReply {
        truncated: truncated || offset + results.len() < total,
        offset,
        results,
    })
}

/// Append one length-prefixed field, so no concatenation of two fields can
/// equal another split of the same bytes.
fn field(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// A computed replacement plan.
struct Plan {
    plan_id: String,
    canon_root: PathBuf,
    /// Each file's edits, by relative path (sorted).
    files: BTreeMap<String, Vec<Edit>>,
    rows: Vec<SearchResultRow>,
}

/// Build the plan for `req` from the files as they are now.
fn plan(root: &Path, req: &SearchReplaceReq, stop: &dyn Fn() -> bool) -> ControlResult<Plan> {
    validate_query(&req.query, &req.include_globs, &req.exclude_globs)?;
    if req.replacement.len() > MAX_REPLACEMENT_BYTES || req.replacement.contains('\0') {
        return Err(invalid(format!(
            "replacement must be at most {MAX_REPLACEMENT_BYTES} bytes without NUL"
        )));
    }
    let canon_root = root.canonicalize().map_err(|e| {
        ControlError::FailedPrecondition(format!("worktree could not be resolved: {e}"))
    })?;
    let search = spec(&req.query, req.regex, req.case_sensitive, req.whole_word);
    let outcome = search_collect_bounded(
        &canon_root,
        &search,
        &filter(&req.include_globs, &req.exclude_globs),
        bounds(MAX_PLAN_MATCHES + 1),
        stop,
    )
    .map_err(ControlError::InvalidArgument)?;
    if stop() {
        return Err(ControlError::Unavailable(
            "the search was interrupted (deadline or disconnect); nothing was planned".into(),
        ));
    }
    if outcome.truncated || outcome.matches.len() > MAX_PLAN_MATCHES {
        return Err(ControlError::ResourceExhausted(format!(
            "replacement plan exceeds {MAX_PLAN_MATCHES} matches or the size budget; narrow the query or globs"
        )));
    }

    let mut hasher = Sha256::new();
    field(&mut hasher, b"thegn-search-replace-plan-v2");
    field(&mut hasher, canon_root.to_string_lossy().as_bytes());
    field(&mut hasher, req.query.as_bytes());
    field(&mut hasher, req.replacement.as_bytes());
    hasher.update([
        u8::from(req.regex),
        u8::from(req.case_sensitive),
        u8::from(req.whole_word),
    ]);
    for list in [&req.include_globs, &req.exclude_globs] {
        hasher.update((list.len() as u64).to_le_bytes());
        for glob in list {
            field(&mut hasher, glob.as_bytes());
        }
    }
    for (path, digest) in &outcome.file_digests {
        field(&mut hasher, path.as_bytes());
        hasher.update(digest);
    }

    let mut files: BTreeMap<String, Vec<Edit>> = BTreeMap::new();
    let mut rows = Vec::with_capacity(outcome.matches.len());
    let mut body = 0usize;
    for m in &outcome.matches {
        if m.captures.iter().map(String::len).sum::<usize>() > MAX_MATCH_CAPTURE_BYTES {
            return Err(ControlError::ResourceExhausted(format!(
                "{}:{}: a match is larger than {MAX_MATCH_CAPTURE_BYTES} bytes; a remote replacement will not render it",
                m.path, m.line
            )));
        }
        let edit = Edit::from_match(m, &req.replacement, search.mode);
        if edit.replacement.len() > MAX_RENDERED_BYTES {
            return Err(ControlError::ResourceExhausted(format!(
                "{}:{}: the rendered replacement exceeds {MAX_RENDERED_BYTES} bytes",
                m.path, m.line
            )));
        }
        body += m.path.len() + m.line_text.len() + edit.replacement.len();
        if body > MAX_PREVIEW_BODY_BYTES {
            return Err(ControlError::ResourceExhausted(
                "replacement preview exceeds its size budget; narrow the query or globs".into(),
            ));
        }
        rows.push(row(m, &req.worktree, Some(edit.replacement.clone())));
        files.entry(m.path.clone()).or_default().push(edit);
    }
    Ok(Plan {
        plan_id: thegn_core::util::hex_lower(hasher.finalize()),
        canon_root,
        files,
        rows,
    })
}

/// Preview (no `plan_id`) or apply (`plan_id` from a preview of the SAME
/// options over the SAME bytes) a replacement in `root`. The caller has
/// confined `root` to a registered local worktree and, for an apply, holds the
/// worktree's git-mutation reservation.
pub(crate) fn replace(
    root: &Path,
    req: &SearchReplaceReq,
    stop: &dyn Fn() -> bool,
) -> ControlResult<SearchReplaceReply> {
    let plan = plan(root, req, stop)?;
    let Some(expected) = &req.plan_id else {
        return Ok(SearchReplaceReply {
            plan_id: plan.plan_id,
            replacements: plan.rows,
            applied: 0,
            files: Vec::new(),
        });
    };
    if *expected != plan.plan_id {
        return Err(ControlError::FailedPrecondition(
            "search replacement plan is stale (the options or a file changed); preview again, nothing was written"
                .into(),
        ));
    }
    let files = plan.files.into_iter().collect();
    let report = crate::search_apply::apply_plan(&plan.canon_root, files).map_err(|refused| {
        ControlError::FailedPrecondition(format!(
            "replacement refused for {}: {}; nothing was written",
            refused.path, refused.reason
        ))
    })?;
    let applied = report.total_applied();
    Ok(SearchReplaceReply {
        plan_id: plan.plan_id,
        replacements: Vec::new(),
        applied,
        files: report
            .files
            .into_iter()
            .map(|f| SearchApplyFile {
                path: f.path,
                applied: f.applied,
                error: f.error,
            })
            .collect(),
    })
}

/// The registered, local spelling of `requested`, matching exactly or through
/// canonicalization (the same aliasing rule as worktree confinement).
fn resolve_local(rows: &[thegn_core::models::WorktreeRow], requested: &str) -> Option<String> {
    let local = |row: &&thegn_core::models::WorktreeRow| {
        let location = row.location.trim();
        location.is_empty() || location == "local"
    };
    if let Some(row) = rows
        .iter()
        .filter(local)
        .find(|row| row.worktree == requested)
    {
        return Some(row.worktree.clone());
    }
    let want = std::fs::canonicalize(requested).ok()?;
    rows.iter()
        .filter(local)
        .find(|row| std::fs::canonicalize(&row.worktree).is_ok_and(|have| have == want))
        .map(|row| row.worktree.clone())
}

impl super::service::DaemonService {
    /// Registered local worktree paths (a database read: no git is run, unlike
    /// a worktree listing).
    async fn local_worktrees(&self) -> ControlResult<Vec<thegn_core::models::WorktreeRow>> {
        self.with_db(|db| {
            use thegn_core::store::WorkspaceStore;
            db.worktrees()
        })
        .await
    }

    pub(crate) async fn native_search_query(
        &self,
        req: SearchQueryReq,
    ) -> ControlResult<SearchQueryReply> {
        if req.all_worktrees && req.worktree.is_some() {
            return Err(invalid("worktree and all_worktrees are mutually exclusive"));
        }
        validate_query(&req.query, &req.include_globs, &req.exclude_globs)?;
        let permit = acquire()?;
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _cancel_guard = CancelGuard(cancelled.clone());
        let rows = self.local_worktrees().await?;
        let targets: Vec<(PathBuf, String)> = if req.all_worktrees {
            rows.iter()
                .filter(|row| {
                    let location = row.location.trim();
                    location.is_empty() || location == "local"
                })
                .map(|row| (PathBuf::from(&row.worktree), row.worktree.clone()))
                .collect()
        } else {
            let requested = req
                .worktree
                .clone()
                .ok_or_else(|| invalid("worktree is required unless all_worktrees is true"))?;
            let path = resolve_local(&rows, &requested).ok_or_else(|| {
                ControlError::NotFound(format!(
                    "local worktree is not registered with thegn: {requested}"
                ))
            })?;
            vec![(PathBuf::from(&path), path)]
        };
        let deadline = Instant::now() + SEARCH_DEADLINE;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let stop = || {
                cancelled.load(std::sync::atomic::Ordering::Acquire) || Instant::now() >= deadline
            };
            query(&targets, &req, &stop)
        })
        .await
        .map_err(|e| ControlError::Internal(anyhow::anyhow!("search worker join: {e}")))?
    }

    pub(crate) async fn native_search_replace(
        &self,
        mut req: SearchReplaceReq,
    ) -> ControlResult<SearchReplaceReply> {
        validate_query(&req.query, &req.include_globs, &req.exclude_globs)?;
        let permit = acquire()?;
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _cancel_guard = CancelGuard(cancelled.clone());
        let rows = self.local_worktrees().await?;
        let worktree = resolve_local(&rows, &req.worktree).ok_or_else(|| {
            ControlError::NotFound(format!(
                "local worktree is not registered with thegn: {}",
                req.worktree
            ))
        })?;
        req.worktree = worktree.clone();
        let applying = req.plan_id.is_some();
        // An apply is a git-level mutation of the checkout: serialize it with
        // the other mutations on this worktree.
        let reservation = if applying {
            Some(super::native_rows::reserve_git_mutation(&worktree)?)
        } else {
            None
        };
        let root = PathBuf::from(&worktree);
        let deadline = Instant::now() + SEARCH_DEADLINE;
        let reply = super::native_rows::spawn_git_mutation(reservation, move || {
            let _permit = permit;
            let stop = || {
                cancelled.load(std::sync::atomic::Ordering::Acquire) || Instant::now() >= deadline
            };
            replace(&root, &req, &stop)
        })
        .await
        .map_err(|e| ControlError::Internal(anyhow::anyhow!("replacement worker join: {e}")))??;
        if reply.applied > 0 {
            self.views.poke(&thegn_core::view::TopicId::Panel(worktree));
        }
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(root: &Path) -> SearchReplaceReq {
        SearchReplaceReq {
            worktree: root.to_string_lossy().into_owned(),
            query: "old".into(),
            replacement: "new".into(),
            regex: false,
            case_sensitive: true,
            whole_word: false,
            include_globs: Vec::new(),
            exclude_globs: Vec::new(),
            plan_id: None,
        }
    }

    fn never() -> bool {
        false
    }

    fn apply_req(root: &Path, plan_id: String) -> SearchReplaceReq {
        SearchReplaceReq {
            plan_id: Some(plan_id),
            ..request(root)
        }
    }

    fn q(root: &Path, query: &str) -> SearchQueryReq {
        SearchQueryReq {
            worktree: Some(root.to_string_lossy().into_owned()),
            all_worktrees: false,
            query: query.into(),
            regex: false,
            case_sensitive: true,
            whole_word: false,
            include_globs: Vec::new(),
            exclude_globs: Vec::new(),
            offset: 0,
            limit: 10,
        }
    }

    fn one(root: &Path) -> Vec<(PathBuf, String)> {
        vec![(root.to_path_buf(), "/work".to_string())]
    }

    #[test]
    fn replacement_preview_lists_exact_hits_and_apply_checks_the_blob_plan() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.txt"), "old old\nuntouched\n").unwrap();
        let preview = replace(root.path(), &request(root.path()), &never).unwrap();
        assert_eq!(preview.replacements.len(), 2);
        assert!(
            preview
                .replacements
                .iter()
                .all(|row| row.replacement.as_deref() == Some("new"))
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("a.txt")).unwrap(),
            "old old\nuntouched\n"
        );

        std::fs::write(root.path().join("a.txt"), "old changed\nuntouched\n").unwrap();
        assert!(matches!(
            replace(
                root.path(),
                &apply_req(root.path(), preview.plan_id.clone()),
                &never
            ),
            Err(ControlError::FailedPrecondition(_))
        ));
        assert_eq!(
            std::fs::read_to_string(root.path().join("a.txt")).unwrap(),
            "old changed\nuntouched\n",
            "a stale plan writes nothing"
        );

        let fresh = replace(root.path(), &request(root.path()), &never).unwrap();
        let reply = replace(root.path(), &apply_req(root.path(), fresh.plan_id), &never).unwrap();
        assert_eq!(reply.applied, 1);
        assert_eq!(reply.files.len(), 1);
        assert!(reply.files[0].error.is_none());
        assert_eq!(
            std::fs::read_to_string(root.path().join("a.txt")).unwrap(),
            "new changed\nuntouched\n"
        );
    }

    #[test]
    fn the_plan_id_binds_options_worktree_and_every_file() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.txt"), "old\n").unwrap();
        std::fs::write(root.path().join("b.txt"), "old\n").unwrap();
        let base = replace(root.path(), &request(root.path()), &never).unwrap();
        let again = replace(root.path(), &request(root.path()), &never).unwrap();
        assert_eq!(base.plan_id, again.plan_id, "a plan id is deterministic");

        let mut other = request(root.path());
        other.replacement = "newer".into();
        let changed = replace(root.path(), &other, &never).unwrap();
        assert_ne!(base.plan_id, changed.plan_id);
        // The id of one set of options cannot authorize another.
        let mut swapped = other.clone();
        swapped.plan_id = Some(base.plan_id.clone());
        assert!(matches!(
            replace(root.path(), &swapped, &never),
            Err(ControlError::FailedPrecondition(_))
        ));
        // Field boundaries are part of the id: ("old","xy") is not ("oldx","y"),
        // although the concatenation of the two fields is the same bytes and
        // both plans hit exactly the same file.
        let bd = tempfile::tempdir().unwrap();
        std::fs::write(bd.path().join("c.txt"), "oldx\n").unwrap();
        let mut a = request(bd.path());
        a.query = "old".into();
        a.replacement = "xy".into();
        let mut b = request(bd.path());
        b.query = "oldx".into();
        b.replacement = "y".into();
        assert_ne!(
            replace(bd.path(), &a, &never).unwrap().plan_id,
            replace(bd.path(), &b, &never).unwrap().plan_id
        );
        let mut globbed = request(root.path());
        globbed.include_globs = vec!["a.txt".into()];
        assert_ne!(
            base.plan_id,
            replace(root.path(), &globbed, &never).unwrap().plan_id
        );
        // A second worktree with identical bytes gets a different id.
        let twin = tempfile::tempdir().unwrap();
        std::fs::write(twin.path().join("a.txt"), "old\n").unwrap();
        std::fs::write(twin.path().join("b.txt"), "old\n").unwrap();
        assert_ne!(
            base.plan_id,
            replace(twin.path(), &request(twin.path()), &never)
                .unwrap()
                .plan_id
        );
    }

    #[test]
    fn a_plan_whose_second_file_drifts_applies_to_neither_file() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.txt"), "old\n").unwrap();
        std::fs::write(root.path().join("b.txt"), "old\n").unwrap();
        let preview = replace(root.path(), &request(root.path()), &never).unwrap();
        std::fs::write(root.path().join("b.txt"), "old plus an edit\n").unwrap();
        let err = replace(
            root.path(),
            &apply_req(root.path(), preview.plan_id),
            &never,
        )
        .unwrap_err();
        assert!(
            matches!(err, ControlError::FailedPrecondition(_)),
            "{err:?}"
        );
        assert_eq!(
            std::fs::read_to_string(root.path().join("a.txt")).unwrap(),
            "old\n",
            "the untouched file was not written either"
        );
    }

    #[test]
    fn a_file_swapped_for_a_symlink_after_the_preview_is_never_written_through() {
        if !crate::platform::test_symlink_supported() {
            return;
        }
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("target.txt"), "old\n").unwrap();
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.txt"), "old\n").unwrap();
        let preview = replace(root.path(), &request(root.path()), &never).unwrap();
        std::fs::remove_file(root.path().join("a.txt")).unwrap();
        crate::platform::test_symlink(
            &outside.path().join("target.txt"),
            &root.path().join("a.txt"),
        )
        .unwrap();
        let err = replace(
            root.path(),
            &apply_req(root.path(), preview.plan_id),
            &never,
        )
        .unwrap_err();
        assert!(
            matches!(err, ControlError::FailedPrecondition(_)),
            "{err:?}"
        );
        assert_eq!(
            std::fs::read_to_string(outside.path().join("target.txt")).unwrap(),
            "old\n"
        );
    }

    #[test]
    fn symlinked_files_and_directories_are_neither_searched_nor_planned() {
        if !crate::platform::test_symlink_supported() {
            return;
        }
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "old\n").unwrap();
        let root = tempfile::tempdir().unwrap();
        crate::platform::test_symlink(outside.path(), &root.path().join("dir")).unwrap();
        crate::platform::test_symlink(
            &outside.path().join("secret.txt"),
            &root.path().join("file.txt"),
        )
        .unwrap();
        let found = query(&one(root.path()), &q(root.path(), "old"), &never).unwrap();
        assert!(found.results.is_empty());
        let preview = replace(root.path(), &request(root.path()), &never).unwrap();
        assert!(preview.replacements.is_empty());
        let applied = replace(
            root.path(),
            &apply_req(root.path(), preview.plan_id),
            &never,
        )
        .unwrap();
        assert_eq!(applied.applied, 0);
        assert_eq!(
            std::fs::read_to_string(outside.path().join("secret.txt")).unwrap(),
            "old\n"
        );
    }

    #[test]
    fn the_git_directory_is_never_searched_or_rewritten() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(".git")).unwrap();
        std::fs::write(root.path().join(".git/config"), "old\n").unwrap();
        std::fs::write(root.path().join("a.txt"), "old\n").unwrap();
        let mut ask = q(root.path(), "old");
        ask.include_globs = vec![".git/**".into(), "**".into()];
        let found = query(&one(root.path()), &ask, &never).unwrap();
        assert_eq!(found.results.len(), 1);
        assert_eq!(found.results[0].path, "a.txt");
        let preview = replace(root.path(), &request(root.path()), &never).unwrap();
        replace(
            root.path(),
            &apply_req(root.path(), preview.plan_id),
            &never,
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join(".git/config")).unwrap(),
            "old\n"
        );
    }

    #[test]
    fn query_respects_globs_and_returns_worktree_coordinates() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.rs"), "alpha\n").unwrap();
        std::fs::write(root.path().join("b.txt"), "alpha\n").unwrap();
        let mut req = q(root.path(), "alpha");
        req.include_globs = vec!["*.rs".into()];
        let reply = query(&one(root.path()), &req, &never).unwrap();
        assert_eq!(reply.results.len(), 1);
        assert_eq!(reply.results[0].path, "a.rs");
        assert_eq!(reply.results[0].worktree, "/work");
        assert_eq!(reply.results[0].column, 1);
        let cancelled = query(&one(root.path()), &q(root.path(), "alpha"), &|| true).unwrap();
        assert!(cancelled.results.is_empty());
        assert!(cancelled.truncated, "an interrupted search says so");
    }

    #[test]
    fn query_pages_and_reports_truncation_at_the_cap() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.txt"), "x\n".repeat(2_500)).unwrap();
        let mut req = q(root.path(), "x");
        req.limit = 100_000;
        let first = query(&one(root.path()), &req, &never).unwrap();
        assert_eq!(first.results.len(), PAGE_MAX, "a page is clamped");
        assert!(first.truncated);
        req.offset = 1_900;
        req.limit = 500;
        let last = query(&one(root.path()), &req, &never).unwrap();
        assert_eq!(last.results.len(), 100, "the cap is 2000 hits in total");
        assert!(last.truncated, "past the cap more exist");
        req.offset = 10;
        req.limit = 5;
        let mid = query(&one(root.path()), &req, &never).unwrap();
        assert_eq!(
            mid.results.iter().map(|r| r.line).collect::<Vec<_>>(),
            [11, 12, 13, 14, 15]
        );
    }

    #[test]
    fn a_pathological_regex_and_a_huge_line_finish_and_stay_bounded() {
        let root = tempfile::tempdir().unwrap();
        // The classic backtracking bomb, on a line long enough to hang a
        // backtracking engine for the age of the universe.
        std::fs::write(
            root.path().join("bomb.txt"),
            format!("{}!\n", "a".repeat(100_000)),
        )
        .unwrap();
        std::fs::write(root.path().join("wide.txt"), "needle ".repeat(200_000)).unwrap();
        let mut req = q(root.path(), "(a+)+$");
        req.regex = true;
        let started = Instant::now();
        let reply = query(&one(root.path()), &req, &never).unwrap();
        assert!(started.elapsed() < Duration::from_secs(20));
        assert!(
            reply
                .results
                .iter()
                .all(|r| r.preview.len() <= PREVIEW_BYTES)
        );
        let mut wide = q(root.path(), "needle");
        wide.limit = 500;
        let reply = query(&one(root.path()), &wide, &never).unwrap();
        // The 1.4 MB line is NOT in the result (over no cap) but its preview is clipped.
        assert!(
            reply
                .results
                .iter()
                .all(|r| r.preview.len() <= PREVIEW_BYTES)
        );
        assert!(reply.truncated);
    }

    #[test]
    fn hostile_options_are_refused_before_any_file_is_read() {
        let root = tempfile::tempdir().unwrap();
        let ask = |edit: &dyn Fn(&mut SearchQueryReq)| {
            let mut r = q(root.path(), "x");
            edit(&mut r);
            query(&one(root.path()), &r, &never)
        };
        assert!(matches!(
            ask(&|r| r.query.clear()),
            Err(ControlError::InvalidArgument(_))
        ));
        assert!(matches!(
            ask(&|r| r.query = "a".repeat(MAX_QUERY_BYTES + 1)),
            Err(ControlError::InvalidArgument(_))
        ));
        assert!(matches!(
            ask(&|r| r.include_globs = vec!["/etc/*".into()]),
            Err(ControlError::InvalidArgument(_))
        ));
        assert!(matches!(
            ask(&|r| r.exclude_globs = vec!["../*".into()]),
            Err(ControlError::InvalidArgument(_))
        ));
        assert!(matches!(
            ask(&|r| r.include_globs = vec!["a/../b".into()]),
            Err(ControlError::InvalidArgument(_))
        ));
        assert!(matches!(
            ask(&|r| r.include_globs = vec!["*a*a*a*a*b".into()]),
            Err(ControlError::InvalidArgument(_))
        ));
        assert!(matches!(
            ask(&|r| r.include_globs = vec!["x".into(); MAX_GLOBS + 1]),
            Err(ControlError::InvalidArgument(_))
        ));
        assert!(matches!(
            ask(&|r| r.include_globs = vec!["a\0b".into()]),
            Err(ControlError::InvalidArgument(_))
        ));
        assert!(matches!(
            ask(&|r| {
                r.regex = true;
                r.query = "(a)".repeat(40);
            }),
            Err(ControlError::InvalidArgument(_))
        ));
        assert!(matches!(
            ask(&|r| {
                r.regex = true;
                r.query = "(".into();
            }),
            Err(ControlError::InvalidArgument(_))
        ));
        let mut big = request(root.path());
        big.replacement = "r".repeat(MAX_REPLACEMENT_BYTES + 1);
        assert!(matches!(
            replace(root.path(), &big, &never),
            Err(ControlError::InvalidArgument(_))
        ));
        // `**` and `*` (one group) stay legal.
        assert!(ask(&|r| r.include_globs = vec!["src/**/*.rs".into()]).is_ok());
    }

    #[test]
    fn oversized_plans_and_matches_are_refused_not_truncated() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("a.txt"),
            "old\n".repeat(MAX_PLAN_MATCHES + 1),
        )
        .unwrap();
        assert!(matches!(
            replace(root.path(), &request(root.path()), &never),
            Err(ControlError::ResourceExhausted(_))
        ));
        let big = tempfile::tempdir().unwrap();
        std::fs::write(
            big.path().join("a.txt"),
            format!("{}\n", "z".repeat(MAX_MATCH_CAPTURE_BYTES + 10)),
        )
        .unwrap();
        let mut req = request(big.path());
        req.regex = true;
        req.query = "z+".into();
        req.replacement = "$0$0".into();
        assert!(matches!(
            replace(big.path(), &req, &never),
            Err(ControlError::ResourceExhausted(_))
        ));
    }

    #[test]
    fn an_interrupted_replacement_plans_and_writes_nothing() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.txt"), "old\n").unwrap();
        let preview = replace(root.path(), &request(root.path()), &never).unwrap();
        let err = replace(
            root.path(),
            &apply_req(root.path(), preview.plan_id),
            &|| true,
        )
        .unwrap_err();
        assert!(matches!(err, ControlError::Unavailable(_)), "{err:?}");
        assert_eq!(
            std::fs::read_to_string(root.path().join("a.txt")).unwrap(),
            "old\n"
        );
    }

    #[test]
    fn search_slots_are_bounded_and_released() {
        let held: Vec<_> = (0..MAX_CONCURRENT_SEARCHES)
            .map(|_| acquire().unwrap())
            .collect();
        assert!(matches!(acquire(), Err(ControlError::Unavailable(_))));
        drop(held);
        assert!(acquire().is_ok());
    }

    #[test]
    fn the_cancel_guard_signals_when_the_request_future_is_dropped() {
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let _guard = CancelGuard(flag.clone());
            assert!(!flag.load(std::sync::atomic::Ordering::Acquire));
        }
        assert!(flag.load(std::sync::atomic::Ordering::Acquire));
    }

    #[test]
    fn worktree_resolution_is_local_only_and_alias_aware() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_string_lossy().into_owned();
        let row = |worktree: &str, location: &str| thegn_core::models::WorktreeRow {
            worktree: worktree.into(),
            branch: String::new(),
            agent: String::new(),
            created_at: 0,
            repo_root: String::new(),
            tab_name: String::new(),
            session_name: String::new(),
            location: location.into(),
            position: 0,
            sandbox_backend: None,
            observed_backend: None,
            folder_id: None,
            env_name: None,
            sandbox_profile: None,
        };
        let rows = vec![row(&path, ""), row("/remote/only", "ssh:box")];
        assert_eq!(resolve_local(&rows, &path), Some(path.clone()));
        assert_eq!(resolve_local(&rows, &format!("{path}/.")), Some(path));
        assert_eq!(resolve_local(&rows, "/remote/only"), None);
        assert_eq!(resolve_local(&rows, "/nowhere"), None);
    }
}
