//! Gitlink/submodule reads and command assembly.
//!
//! The domain types live in thegn_core; this module is deliberately only the
//! provider-side adapter. Summaries are local-object-only and never fetch as a
//! side effect of rendering.

use anyhow::{Context, Result};
use std::collections::HashMap;

use thegn_core::git_operand as op;
use thegn_core::remote::GitLoc;
use thegn_core::submodule::{
    AncestorFacts, SubmoduleConflict, SubmoduleDiff, SubmoduleDiffKind, SubmoduleDirection,
    SubmoduleState, SubmoduleSummary, direction_from_ancestors,
};

use super::{run, run_text_strict, run_w};

/// Recursive initialization is blocked until the complete nested metadata
/// closure can be pinned and approved at the executing repository authority.
#[derive(Debug)]
pub(crate) struct RecursiveSubmoduleInitRefused;

impl std::fmt::Display for RecursiveSubmoduleInitRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "recursive submodule initialization requires approval of the pinned nested closure",
        )
    }
}

impl std::error::Error for RecursiveSubmoduleInitRefused {}

/// Parse the mode-160000 entries from git diff --raw -z output.
///
/// With `-z`, Git terminates the header and pathname with NULs rather than
/// using the tab separator used by the human-readable form: `header\0path\0`.
/// Keep accepting the tab form for small fixture callers, but parse the real
/// wire format as pairs so live gitlink diffs cannot disappear.
pub(super) fn parse_raw_diffs(output: &str) -> Result<Vec<SubmoduleDiff>> {
    let mut records = output.split('\0');
    let mut diffs = Vec::new();
    while let Some(record) = records.next() {
        if record.is_empty() {
            continue;
        }
        let (header, path) = if let Some((header, path)) = record.split_once('\t') {
            (header, path)
        } else {
            let Some(path) = records.next() else {
                anyhow::bail!("git diff --raw returned a truncated record")
            };
            (record, path)
        };
        let is_nul_record = record.split_once('\t').is_none();
        let mut fields = header.split_whitespace();
        let old_mode = fields
            .next()
            .ok_or_else(|| anyhow::anyhow!("git diff --raw returned a short header"))?
            .trim_start_matches(':');
        let new_mode = fields
            .next()
            .ok_or_else(|| anyhow::anyhow!("git diff --raw returned a short header"))?;
        let old_sha = fields
            .next()
            .ok_or_else(|| anyhow::anyhow!("git diff --raw returned a short header"))?;
        let new_sha = fields
            .next()
            .ok_or_else(|| anyhow::anyhow!("git diff --raw returned a short header"))?;
        let status = fields
            .next()
            .ok_or_else(|| anyhow::anyhow!("git diff --raw returned a short header"))?;
        if fields.next().is_some() {
            anyhow::bail!("git diff --raw returned a header with extra fields");
        }
        if path.is_empty() {
            anyhow::bail!("git diff --raw returned an empty path record");
        }
        let has_second_rename_path =
            is_nul_record && matches!(status.as_bytes().first(), Some(b'R' | b'C'));
        if has_second_rename_path {
            let Some(second_path) = records.next() else {
                anyhow::bail!("git diff --raw returned a truncated rename/copy record")
            };
            if second_path.is_empty() {
                anyhow::bail!("git diff --raw returned an empty rename/copy path");
            }
        }
        if old_mode == "160000" || new_mode == "160000" {
            let kind = if old_sha.chars().all(|c| c == '0') {
                SubmoduleDiffKind::Added
            } else if new_sha.chars().all(|c| c == '0') {
                SubmoduleDiffKind::Deleted
            } else {
                // A raw rename can carry two paths. Gitlinks are still atomic;
                // retain the first path, which is the stable path used by the
                // ordinary diff join. The status is otherwise not interpreted.
                SubmoduleDiffKind::Changed
            };
            diffs.push(SubmoduleDiff {
                path: path.to_string(),
                old_sha: old_sha.to_string(),
                new_sha: new_sha.to_string(),
                kind,
            });
        }
    }
    Ok(diffs)
}

fn has_gitmodules(loc: &GitLoc) -> Result<bool> {
    match loc {
        GitLoc::Local(path) => {
            anyhow::ensure!(path.is_dir(), "selected submodule worktree is unavailable");
            anyhow::ensure!(
                thegn_core::git_memo::git_dir(path).is_some(),
                "selected path is not a valid worktree"
            );
            match std::fs::symlink_metadata(path.join(".gitmodules")) {
                Ok(metadata) if metadata.is_file() => Ok(true),
                Ok(_) => anyhow::bail!(".gitmodules exists but is not a regular file"),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error).context("stat .gitmodules"),
            }
        }
        // A remote/provider checkout cannot be inspected with local fs APIs.
        // The committed root-level file is the useful lifecycle signal there
        // (`states` reads `HEAD:.gitmodules`); a failed probe is an error.
        _ => super::run_status(loc, &["cat-file", "-e", "HEAD:.gitmodules"])
            .map(|(exit, _)| exit == 0),
    }
}

#[cfg(test)]
pub(super) fn status_marks_submodule(status: &[super::FileStatus], path: &str) -> (bool, bool) {
    let mut dirty = false;
    let mut untracked = false;
    for row in status {
        if !thegn_core::submodule::is_submodule_descendant(&row.path, path) {
            continue;
        }
        if row.unstaged == '?' || row.staged == '?' {
            untracked = true;
        }
        if matches!(row.staged, 'M' | 'm') || matches!(row.unstaged, 'M' | 'm') {
            dirty = true;
        }
    }
    (dirty, untracked)
}

pub(super) fn parse_stage_gitlinks(out: &str) -> Result<HashMap<String, String>> {
    let mut result = HashMap::new();
    for (index, record) in out
        .split('\0')
        .filter(|record| !record.is_empty())
        .enumerate()
    {
        let (meta, path) = record.split_once('\t').ok_or_else(|| {
            anyhow::anyhow!("git ls-files --stage record {index} has no path separator")
        })?;
        let mut fields = meta.split(' ');
        let (mode, sha, stage) = match (fields.next(), fields.next(), fields.next(), fields.next())
        {
            (Some(mode), Some(sha), Some(stage), None) => (mode, sha, stage),
            _ => anyhow::bail!("git ls-files --stage record {index} has the wrong field count"),
        };
        if !valid_mode(mode) {
            anyhow::bail!("git ls-files --stage record {index} has an invalid mode");
        }
        if !valid_oid(sha) {
            anyhow::bail!("git ls-files --stage record {index} has an invalid object id");
        }
        if !matches!(stage, "0" | "1" | "2" | "3") {
            anyhow::bail!("git ls-files --stage record {index} has an invalid stage");
        }
        if path.is_empty() {
            anyhow::bail!("git ls-files --stage record {index} has an empty path");
        }
        if mode == "160000" {
            result.insert(path.to_string(), sha.to_string());
        }
    }
    Ok(result)
}

fn recorded_gitlinks(loc: &GitLoc) -> Result<HashMap<String, String>> {
    let out = run_text_strict(loc, &["ls-files", "--stage", "-z", "--"])?;
    parse_stage_gitlinks(&out)
}

/// Read top-level submodule state from superproject metadata only. Nested
/// worktrees are not inspected because they may contain repository-controlled
/// config. An absent root .gitmodules is an empty state, not an error.
pub(crate) fn states(loc: &GitLoc) -> Result<Vec<SubmoduleState>> {
    if !has_gitmodules(loc)? {
        return Ok(Vec::new());
    }
    let recorded = recorded_gitlinks(loc)?;
    let gitmodules = match loc {
        GitLoc::Local(path) => std::fs::read_to_string(path.join(".gitmodules"))?,
        _ => run_text_strict(loc, &["show", "HEAD:.gitmodules"])?,
    };
    let pointer_diffs = match diffs(loc, "HEAD") {
        Ok(pointer_diffs) => pointer_diffs,
        // `git diff --cached HEAD` cannot name an unborn HEAD (a fresh
        // repository after `git submodule add`, before the first commit).
        // Nothing is committed there, so every recorded gitlink is an addition.
        Err(error) => {
            if !head_is_unborn(loc)? {
                return Err(error);
            }
            unborn_head_diffs(&recorded)
        }
    };
    metadata_states(loc, &gitmodules, &recorded, &pointer_diffs)
}

/// Whether `HEAD` names no commit yet. A failed `rev-parse` resolution alone
/// is not proof: a symbolic HEAD aimed at a malformed branch ref exits 1 too.
/// Require HEAD to resolve as a valid symbolic branch ref before treating the
/// missing target as unborn, so broken repositories preserve their error.
fn head_is_unborn(loc: &GitLoc) -> Result<bool> {
    let (exit, _) = super::run_status(loc, &["rev-parse", "--verify", "--quiet", "HEAD"])?;
    match exit {
        0 => Ok(false),
        1 => {
            let (sym_exit, reference) =
                super::run_status(loc, &["symbolic-ref", "--quiet", "HEAD"])?;
            Ok(sym_exit == 0 && reference.trim().starts_with("refs/heads/"))
        }
        other => anyhow::bail!("git rev-parse HEAD exited with status {other}"),
    }
}

/// Read-only probes in `summary` must never trigger a promisor lazy fetch.
fn run_status_no_fetch(loc: &GitLoc, args: &[&str]) -> Result<(i32, String)> {
    super::run_status_with_env(loc, &[("GIT_NO_LAZY_FETCH", "1")], args)
}

/// The index-versus-HEAD gitlink transitions of a repository with no commit:
/// each recorded gitlink was added. Sorted by path for a stable order.
fn unborn_head_diffs(recorded: &HashMap<String, String>) -> Vec<SubmoduleDiff> {
    let mut diffs: Vec<SubmoduleDiff> = recorded
        .iter()
        .map(|(path, sha)| SubmoduleDiff {
            path: path.clone(),
            old_sha: "0".repeat(sha.len()),
            new_sha: sha.clone(),
            kind: SubmoduleDiffKind::Added,
        })
        .collect();
    diffs.sort_by(|a, b| a.path.cmp(&b.path));
    diffs
}

/// Build conservative states from superproject metadata without launching Git
/// with a submodule as its working directory. Nested worktree cleanliness and
/// checked-out revisions remain unknown, so registered gitlinks are dirty
/// until a sandbox-authorized read can establish their state.
pub(crate) fn metadata_states(
    loc: &GitLoc,
    gitmodules: &str,
    recorded: &HashMap<String, String>,
    pointer_diffs: &[SubmoduleDiff],
) -> Result<Vec<SubmoduleState>> {
    let specs = thegn_core::submodule::parse_gitmodules(gitmodules)
        .map_err(|error| anyhow::anyhow!("parse .gitmodules: {error}"))?;
    let states = specs
        .into_iter()
        .filter_map(|spec| {
            let recorded_sha = recorded.get(&spec.path)?.clone();
            let initialized = match loc {
                GitLoc::Local(root) => root.join(&spec.path).join(".git").exists(),
                _ => false,
            };
            let pointer_changed = pointer_diffs.iter().any(|diff| diff.path == spec.path);
            Some(SubmoduleState {
                path: spec.path,
                recorded_sha,
                checked_out_sha: String::new(),
                initialized,
                dirty: true,
                untracked: false,
                pointer: if pointer_changed {
                    thegn_core::submodule::SubmodulePointer::Moved
                } else {
                    thegn_core::submodule::SubmodulePointer::Unknown
                },
            })
        })
        .collect();
    Ok(states)
}

pub(crate) fn dirty_from_states(states: &[SubmoduleState]) -> bool {
    states.iter().any(|state| {
        state.dirty
            || state.untracked
            || !state.initialized
            || !matches!(
                state.pointer,
                thegn_core::submodule::SubmodulePointer::Clean
            )
    })
}

#[cfg(test)]
pub(crate) fn dirty_from_outputs(submodule_output: &str, ordinary_output: &str) -> Result<bool> {
    let ordinary = super::parse_status_porcelain(ordinary_output)?;
    let mut states = thegn_core::submodule::parse_submodule_status(submodule_output)
        .map_err(|e| anyhow::anyhow!("parse submodule status: {e}"))?;
    for state in &mut states {
        let (dirty, untracked) = status_marks_submodule(&ordinary, &state.path);
        state.dirty = dirty;
        state.untracked = untracked;
    }
    Ok(dirty_from_states(&states))
}

pub(crate) fn diffs(loc: &GitLoc, base: &str) -> Result<Vec<SubmoduleDiff>> {
    // `base` sits in an option-parsing position: an option-shaped value such
    // as `--output=<file>` would make this read write a file.
    let base = op::revision(base)?;
    let mut args = vec!["-c", "core.quotePath=false", "diff"];
    if base == "HEAD" {
        // For the current worktree, compare only the index with HEAD. Gitlink
        // entries are then read from superproject metadata without probing the
        // nested checkout's HEAD.
        args.push("--cached");
    }
    args.extend(["--raw", "-z", "--no-renames", "--abbrev=64", base]);
    let out = run(loc, &args)?;
    parse_raw_diffs(&out)
}

fn ancestor(loc: &GitLoc, older: &str, newer: &str) -> Result<Option<bool>> {
    let (exit, _) = run_status_no_fetch(loc, &["merge-base", "--is-ancestor", older, newer])?;
    match exit {
        0 => Ok(Some(true)),
        1 => Ok(Some(false)),
        128 => anyhow::bail!("git merge-base could not read an object: {}", older),
        other => anyhow::bail!("git merge-base ancestor probe exited with status {other}"),
    }
}

/// Whether `oid` names an object in the local object database. `cat-file -e`
/// exits 1 for a well-formed id that is absent; any other failure is an error.
fn object_present(loc: &GitLoc, oid: &str) -> Result<bool> {
    let (exit, _) = run_status_no_fetch(loc, &["cat-file", "-e", oid])?;
    match exit {
        0 => Ok(true),
        1 => Ok(false),
        other => anyhow::bail!("git cat-file object probe exited with status {other}"),
    }
}

pub(crate) fn summary(
    loc: &GitLoc,
    old: &str,
    new: &str,
    limit: usize,
) -> Result<SubmoduleSummary> {
    // Both ids reach `merge-base` and `log` in option-parsing positions.
    let (old, new) = (op::revision(old)?, op::revision(new)?);
    if old == new {
        return Ok(SubmoduleSummary::bounded(
            SubmoduleDirection::Unknown,
            Vec::new(),
            limit,
            false,
        ));
    }
    // A pointer whose commit is not in the local object database (the usual
    // offline case, and the all-zero side of an added or deleted gitlink)
    // degrades to an unavailable summary. It is never fetched and never an
    // error: `merge-base` would exit 128 for it.
    for pointer in [old, new] {
        if !object_present(loc, pointer)? {
            return Ok(SubmoduleSummary::bounded(
                SubmoduleDirection::Unknown,
                Vec::new(),
                limit,
                true,
            ));
        }
    }
    let facts = AncestorFacts {
        old_is_ancestor: ancestor(loc, old, new)?,
        new_is_ancestor: ancestor(loc, new, old)?,
    };
    let direction = direction_from_ancestors(facts);
    if matches!(direction, SubmoduleDirection::Unknown) {
        return Ok(SubmoduleSummary::bounded(
            direction,
            Vec::new(),
            limit,
            true,
        ));
    }
    let (from, to) = if direction == SubmoduleDirection::Rewind {
        (new, old)
    } else {
        (old, new)
    };
    let cap = limit.min(SubmoduleSummary::DEFAULT_LIMIT).saturating_add(1);
    let cap_s = cap.to_string();
    let range = format!("{from}..{to}");
    let (exit, output) =
        run_status_no_fetch(loc, &["log", "--format=%h", "--max-count", &cap_s, &range])?;
    anyhow::ensure!(exit == 0, "git submodule log exited with status {exit}");
    Ok(SubmoduleSummary::bounded(
        direction,
        output
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect(),
        limit,
        false,
    ))
}

pub(crate) fn init(loc: &GitLoc, recursive: bool) -> Result<()> {
    if recursive {
        return Err(RecursiveSubmoduleInitRefused.into());
    }
    // Host-automatic Git runs no hooks (THE-225). Git hands this `-c` down to
    // the checkout it runs in each submodule.
    let args = [
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "submodule.recurse=false",
        "submodule",
        "update",
        "--init",
    ];
    run_w(loc, &[], &args).map(|_| ())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TreeEntry {
    mode: String,
    sha: String,
}

/// Budgets for conflict enrichment. Exceeding any of them is an error, never a
/// silently truncated (partially trusted) conflict set.
const MAX_CONFLICT_PATHS: usize = 20_000;
const MAX_CONFLICT_PATH_BYTES: usize = 4 * 1024 * 1024;
/// Path bytes per `ls-tree` invocation, so argv length never depends on the
/// size of the conflict set (well under the platform ARG_MAX floor).
const CHUNK_PATH_BYTES: usize = 48 * 1024;
const CHUNK_MAX_PATHS: usize = 1024;
const ENRICH_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);

fn valid_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn valid_mode(s: &str) -> bool {
    s.len() == 6 && s.bytes().all(|b| (b'0'..=b'7').contains(&b))
}

/// Parse `git ls-tree -z` output for a set of requested paths, all-or-error:
/// every record must be well formed (valid mode and object id), name a
/// requested path, and appear at most once. Requested paths with no record are
/// simply absent from the result (a valid tree lookup outcome).
fn parse_tree_entries(
    output: &str,
    requested: &std::collections::HashSet<&str>,
) -> Result<HashMap<String, TreeEntry>> {
    let mut found: HashMap<String, TreeEntry> = HashMap::new();
    for record in output.split('\0').filter(|record| !record.is_empty()) {
        let (meta, path) = record
            .split_once('\t')
            .ok_or_else(|| anyhow::anyhow!("git ls-tree returned a malformed record"))?;
        let mut fields = meta.split(' ');
        let (mode, _kind, sha) = match (fields.next(), fields.next(), fields.next(), fields.next())
        {
            (Some(m), Some(k), Some(s), None) => (m, k, s),
            _ => anyhow::bail!("git ls-tree record has the wrong field count"),
        };
        if !valid_mode(mode) || !valid_oid(sha) {
            anyhow::bail!("git ls-tree record has an invalid mode or object id");
        }
        if !requested.contains(path) {
            anyhow::bail!("git ls-tree returned an unrequested entry {path:?}");
        }
        let entry = TreeEntry {
            mode: mode.to_string(),
            sha: sha.to_string(),
        };
        if found.insert(path.to_string(), entry).is_some() {
            anyhow::bail!("git ls-tree returned duplicate records for {path:?}");
        }
    }
    Ok(found)
}

/// Resolve every path in `paths` against `tree` with chunked `ls-tree` calls
/// (a number of processes proportional to total path bytes / chunk size, not
/// to the path count).
fn tree_entries(
    loc: &GitLoc,
    tree: &str,
    paths: &[&str],
    deadline: std::time::Instant,
) -> Result<HashMap<String, TreeEntry>> {
    let mut all = HashMap::new();
    let mut start = 0;
    while start < paths.len() {
        if std::time::Instant::now() >= deadline {
            anyhow::bail!("submodule conflict enrichment exceeded its time budget");
        }
        let mut end = start;
        let mut bytes = 0usize;
        while end < paths.len()
            && end - start < CHUNK_MAX_PATHS
            && (end == start || bytes + paths[end].len() <= CHUNK_PATH_BYTES)
        {
            bytes += paths[end].len();
            end += 1;
        }
        let chunk = &paths[start..end];
        let mut args: Vec<&str> = vec!["ls-tree", "-z", tree, "--"];
        args.extend_from_slice(chunk);
        let output = run(loc, &args)?;
        let requested: std::collections::HashSet<&str> = chunk.iter().copied().collect();
        for (path, entry) in parse_tree_entries(&output, &requested)? {
            if all.insert(path.clone(), entry).is_some() {
                anyhow::bail!("git ls-tree returned duplicate records for {path:?}");
            }
        }
        start = end;
    }
    Ok(all)
}

/// Resolve mode-160000 conflict tips from the merge input trees, not the
/// current index. `merge-tree --write-tree` operates entirely in the object
/// database and therefore does not create the unmerged index records that
/// `git ls-files -u` would require. `base` is read when supplied so an
/// unavailable explicit merge input fails closed just like ours/theirs.
///
/// Lookups are batched per tree and bounded by path-count, path-byte and
/// wall-time budgets; exceeding any budget is an error (fail closed).
pub(crate) fn conflicts(
    loc: &GitLoc,
    paths: &[String],
    base: Option<&str>,
    ours: &str,
    theirs: &str,
) -> Result<Vec<SubmoduleConflict>> {
    if paths.len() > MAX_CONFLICT_PATHS {
        anyhow::bail!(
            "too many conflict paths for submodule enrichment: {} > {MAX_CONFLICT_PATHS}",
            paths.len()
        );
    }
    let total_bytes: usize = paths.iter().map(String::len).sum();
    if total_bytes > MAX_CONFLICT_PATH_BYTES {
        anyhow::bail!(
            "conflict paths too large for submodule enrichment: {total_bytes} > {MAX_CONFLICT_PATH_BYTES} bytes"
        );
    }
    // The trees precede `--` in the `ls-tree` argv, so refuse option shapes.
    if let Some(tree) = base {
        op::revision(tree)?;
    }
    let (ours, theirs) = (op::revision(ours)?, op::revision(theirs)?);
    let deadline = std::time::Instant::now() + ENRICH_DEADLINE;
    let mut unique: Vec<&str> = Vec::with_capacity(paths.len());
    let mut seen = std::collections::HashSet::new();
    for path in paths {
        if seen.insert(path.as_str()) {
            unique.push(path.as_str());
        }
    }
    // The base lookup only validates availability of an explicit merge input.
    if let Some(tree) = base {
        tree_entries(loc, tree, &unique, deadline)?;
    }
    let ours_entries = tree_entries(loc, ours, &unique, deadline)?;
    let theirs_entries = tree_entries(loc, theirs, &unique, deadline)?;

    let mut conflicts = Vec::new();
    for path in paths {
        let ours_entry = ours_entries.get(path);
        let theirs_entry = theirs_entries.get(path);
        // A path is a gitlink conflict when either merge side carries the
        // atomic gitlink mode.
        if ours_entry.is_none_or(|entry| entry.mode != "160000")
            && theirs_entry.is_none_or(|entry| entry.mode != "160000")
        {
            continue;
        }
        conflicts.push(SubmoduleConflict {
            path: path.clone(),
            ours_sha: ours_entry.map(|e| e.sha.clone()).unwrap_or_default(),
            theirs_sha: theirs_entry.map(|e| e.sha.clone()).unwrap_or_default(),
        });
    }
    Ok(conflicts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::PlumbingOps;
    use crate::git::testutil::{TestRepo, git_in};

    #[test]
    fn states_without_gitmodules_is_empty_ok() {
        let repo = TestRepo::new("submodule-states-no-gitmodules");
        assert!(states(&repo.loc()).unwrap().is_empty());
    }

    #[test]
    fn invalid_gitmodules_metadata_is_an_error_not_absence() {
        let repo = TestRepo::new("submodule-states-invalid-gitmodules");
        std::fs::create_dir(repo.dir.join(".gitmodules")).unwrap();
        assert!(states(&repo.loc()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn dangling_gitmodules_link_is_an_error_not_absence() {
        let repo = TestRepo::new("submodule-states-dangling-gitmodules");
        std::os::unix::fs::symlink("missing-target", repo.dir.join(".gitmodules")).unwrap();
        assert!(states(&repo.loc()).is_err());
    }

    #[test]
    fn missing_worktree_is_an_error_not_empty_submodule_state() {
        let repo = TestRepo::new("submodule-states-missing-worktree");
        let missing = GitLoc::Local(repo.dir.join("missing-checkout"));
        assert!(states(&missing).is_err());
    }

    #[test]
    fn states_before_the_first_commit_report_recorded_gitlinks_as_moved() {
        // `git submodule add` in a fresh repository: `.gitmodules` and the
        // gitlink are present while HEAD is still unborn.
        let repo = TestRepo::new("submodule-states-unborn-head");
        std::fs::write(
            repo.dir.join(".gitmodules"),
            "[submodule \"vendor/lib\"]\n\tpath = vendor/lib\n\turl = https://example.invalid/lib.git\n",
        )
        .unwrap();
        let sha = "a".repeat(40);
        git_in(
            &repo.dir,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{sha},vendor/lib"),
            ],
        );
        let got = states(&repo.loc()).unwrap();
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].path, "vendor/lib");
        assert_eq!(got[0].recorded_sha, sha);
        assert_eq!(
            got[0].pointer,
            thegn_core::submodule::SubmodulePointer::Moved
        );
    }

    #[test]
    fn summary_of_a_locally_missing_pointer_is_unavailable_not_an_error() {
        let repo = TestRepo::new("submodule-summary-missing-object");
        git_in(&repo.dir, &["config", "user.name", "t"]);
        git_in(&repo.dir, &["config", "user.email", "t@e"]);
        git_in(&repo.dir, &["config", "commit.gpgsign", "false"]);
        repo.commit_file("base.txt", "base\n", "base");
        let present = repo.head();
        let missing = "b".repeat(40);
        for (old, new) in [
            (present.as_str(), missing.as_str()),
            (missing.as_str(), present.as_str()),
            // The all-zero side of an added gitlink.
            ("0000000000000000000000000000000000000000", present.as_str()),
        ] {
            let got = summary(&repo.loc(), old, new, 10).unwrap();
            assert!(got.unavailable, "{old}..{new}: {got:?}");
            assert_eq!(got.direction, SubmoduleDirection::Unknown);
            assert!(got.commits.is_empty());
        }
    }

    #[test]
    fn states_with_a_corrupted_branch_ref_is_an_error_not_unborn() {
        let repo = TestRepo::new("submodule-states-corrupt-head");
        repo.commit_file("base.txt", "base\n", "base");
        std::fs::write(
            repo.dir.join(".gitmodules"),
            "[submodule \"vendor/lib\"]\n\tpath = vendor/lib\n\turl = https://example.invalid/lib.git\n",
        )
        .unwrap();
        let sha = "a".repeat(40);
        git_in(
            &repo.dir,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{sha},vendor/lib"),
            ],
        );
        // The index is intact, but the symbolic HEAD points at a malformed
        // loose branch ref. Resolution fails without proving HEAD is unborn.
        std::fs::write(repo.dir.join(".git/refs/heads/main"), "not an object id\n").unwrap();
        assert!(states(&repo.loc()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn summary_does_not_lazy_fetch_a_missing_promisor_object() {
        use std::os::unix::fs::PermissionsExt as _;

        let source = TestRepo::new("submodule-summary-promisor-source");
        git_in(&source.dir, &["config", "user.name", "t"]);
        git_in(&source.dir, &["config", "user.email", "t@e"]);
        git_in(&source.dir, &["config", "commit.gpgsign", "false"]);
        source.commit_file("img.png", "promised image", "base");
        git_in(&source.dir, &["config", "uploadpack.allowFilter", "true"]);

        let temp = tempfile::tempdir().unwrap();
        let clone_dir = temp.path().join("partial");
        let source_url = format!("file://{}", source.dir.display());
        git_in(
            temp.path(),
            &[
                "clone",
                "-q",
                "--filter=blob:none",
                "--no-checkout",
                &source_url,
                clone_dir.to_str().unwrap(),
            ],
        );
        let marker = temp.path().join("fetch-attempted");
        let helper = temp.path().join("fetch-helper.sh");
        std::fs::write(
            &helper,
            format!(
                "#!/bin/sh\nprintf attempted > '{}'\nexit 1\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        git_in(&clone_dir, &["config", "protocol.ext.allow", "always"]);
        let helper_url = format!("ext::{}", helper.display());
        git_in(&clone_dir, &["remote", "set-url", "origin", &helper_url]);

        let loc = GitLoc::for_worktree(&clone_dir);
        let present = source.head();
        let missing = "b".repeat(40);
        let got = summary(&loc, &present, &missing, 10).unwrap();
        assert!(got.unavailable, "{got:?}");
        assert_eq!(got.direction, SubmoduleDirection::Unknown);
        assert!(got.commits.is_empty());
        assert!(
            !marker.exists(),
            "summary attempted to fetch a missing promisor object"
        );
    }

    #[test]
    fn summary_lists_the_commits_of_a_forward_move() {
        let repo = TestRepo::new("submodule-summary-forward");
        git_in(&repo.dir, &["config", "user.name", "t"]);
        git_in(&repo.dir, &["config", "user.email", "t@e"]);
        git_in(&repo.dir, &["config", "commit.gpgsign", "false"]);
        repo.commit_file("f.txt", "one\n", "one");
        let old = repo.head();
        repo.commit_file("f.txt", "two\n", "two");
        let new = repo.head();
        let got = summary(&repo.loc(), &old, &new, 10).unwrap();
        assert_eq!(got.direction, SubmoduleDirection::Forward);
        assert_eq!(got.commits.len(), 1);
        assert!(!got.unavailable);
    }

    #[test]
    fn recursive_initialization_is_refused_with_a_typed_reason() {
        let repo = TestRepo::new("submodule-recursive-refused");
        let error = init(&repo.loc(), true).unwrap_err();
        assert!(
            error
                .downcast_ref::<RecursiveSubmoduleInitRefused>()
                .is_some()
        );
    }

    /// An option-shaped base must be refused before git runs: `git diff
    /// --output=<file>` would otherwise create the named file from a read.
    #[test]
    fn diffs_refuse_an_option_shaped_base_without_writing_a_file() {
        let repo = TestRepo::new("submodule-diffs-option-base");
        let planted = repo.dir.join("planted-by-diff");
        let base = format!("--output={}", planted.display());
        assert!(diffs(&repo.loc(), &base).is_err());
        assert!(!planted.exists(), "git diff wrote {planted:?}");
    }

    #[test]
    fn summary_and_conflicts_refuse_option_shaped_revisions() {
        let repo = TestRepo::new("submodule-option-revisions");
        let loc = repo.loc();
        let refused = |error: anyhow::Error| {
            error
                .downcast_ref::<thegn_core::git_operand::OperandError>()
                .is_some()
        };
        assert!(refused(summary(&loc, "--all", "HEAD", 5).unwrap_err()));
        assert!(refused(summary(&loc, "HEAD", "--all", 5).unwrap_err()));
        let paths = vec!["vendor/lib".to_string()];
        assert!(refused(
            conflicts(&loc, &paths, None, "--name-only", "HEAD").unwrap_err()
        ));
        assert!(refused(
            conflicts(&loc, &paths, None, "HEAD", "--name-only").unwrap_err()
        ));
        assert!(refused(
            conflicts(&loc, &paths, Some("--name-only"), "HEAD", "HEAD").unwrap_err()
        ));
    }

    #[test]
    fn raw_parser_keeps_only_gitlinks_and_classifies_add_delete() {
        let out = ":100644 160000 0000000 bbbbbbb A\tvendor/lib\0:160000 0000000 aaaaaaa 0000000 D\tvendor/old\0:100644 100644 aaaaaaa bbbbbbb M\ttext\0";
        let diffs = parse_raw_diffs(out).unwrap();
        assert_eq!(diffs.len(), 2);
        assert_eq!(diffs[0].kind, SubmoduleDiffKind::Added);
        assert_eq!(diffs[1].kind, SubmoduleDiffKind::Deleted);
    }

    #[test]
    fn raw_parser_accepts_git_real_nul_header_path_pairs() {
        let out = ":100644 160000 0000000 bbbbbbb A\0vendor/lib\0:160000 0000000 aaaaaaa 0000000 D\0vendor/old\0";
        let diffs = parse_raw_diffs(out).unwrap();
        assert_eq!(diffs.len(), 2);
        assert_eq!(diffs[0].path, "vendor/lib");
        assert_eq!(diffs[0].kind, SubmoduleDiffKind::Added);
        assert_eq!(diffs[1].path, "vendor/old");
        assert_eq!(diffs[1].kind, SubmoduleDiffKind::Deleted);
    }

    #[test]
    fn tree_parser_is_all_or_error() {
        let sha = "a".repeat(40);
        let req: std::collections::HashSet<&str> = ["vendor/lib", "b"].into_iter().collect();
        let ok = format!("160000 commit {sha}\tvendor/lib\0");
        let got = parse_tree_entries(&ok, &req).unwrap();
        assert_eq!(got["vendor/lib"].mode, "160000");
        assert_eq!(got["vendor/lib"].sha, sha);
        assert!(parse_tree_entries("", &req).unwrap().is_empty());
        assert!(parse_tree_entries("not-a-tree-record\0", &req).is_err());
        // unrequested, duplicate, bad mode, bad oid, bad field count
        assert!(parse_tree_entries(&format!("160000 commit {sha}\tother\0"), &req).is_err());
        assert!(parse_tree_entries(&format!("{ok}{ok}"), &req).is_err());
        assert!(parse_tree_entries(&format!("16x000 commit {sha}\tb\0"), &req).is_err());
        assert!(parse_tree_entries("160000 commit aaaaaaa\tb\0", &req).is_err());
        assert!(parse_tree_entries(&format!("160000 commit {sha} x\tb\0"), &req).is_err());
    }

    #[test]
    fn conflicts_refuse_over_budget_path_sets() {
        let repo = TestRepo::new("submodule-conflict-budget");
        let many: Vec<String> = (0..=MAX_CONFLICT_PATHS).map(|i| format!("p{i}")).collect();
        assert!(conflicts(&repo.loc(), &many, None, "HEAD", "HEAD").is_err());
        let huge = vec!["x".repeat(MAX_CONFLICT_PATH_BYTES + 1)];
        assert!(conflicts(&repo.loc(), &huge, None, "HEAD", "HEAD").is_err());
    }

    #[test]
    fn conflicts_read_divergent_gitlinks_from_merge_input_trees() {
        let repo = TestRepo::new("submodule-conflict-trees");
        git_in(&repo.dir, &["config", "user.name", "t"]);
        git_in(&repo.dir, &["config", "user.email", "t@e"]);
        git_in(&repo.dir, &["config", "commit.gpgsign", "false"]);
        repo.commit_file("base.txt", "base\n", "base");
        let base = repo.head();

        // Existing commit objects serve as valid gitlink targets. The
        // superproject conflict below deliberately has no unmerged index.
        git_in(&repo.dir, &["checkout", "-q", "-b", "target-one"]);
        repo.commit_file("one.txt", "one\n", "target one");
        let one = repo.head();
        git_in(&repo.dir, &["checkout", "-q", &base]);
        git_in(&repo.dir, &["checkout", "-q", "-b", "target-two"]);
        repo.commit_file("two.txt", "two\n", "target two");
        let two = repo.head();

        git_in(&repo.dir, &["checkout", "-q", &base]);
        git_in(&repo.dir, &["checkout", "-q", "-b", "ours"]);
        git_in(
            &repo.dir,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{one},vendor/lib"),
            ],
        );
        git_in(&repo.dir, &["commit", "-q", "-m", "ours pointer"]);
        let ours = repo.head();

        git_in(&repo.dir, &["checkout", "-q", &base]);
        git_in(&repo.dir, &["checkout", "-q", "-b", "theirs"]);
        git_in(
            &repo.dir,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{two},vendor/lib"),
            ],
        );
        git_in(&repo.dir, &["commit", "-q", "-m", "theirs pointer"]);
        let theirs = repo.head();

        let paths = match crate::git::CliGit
            .merge_tree(&repo.loc(), &ours, &theirs)
            .unwrap()
        {
            crate::git::MergeTreeOutcome::Conflict { paths, .. } => paths,
            other => panic!("expected a gitlink conflict, got {other:?}"),
        };
        let got = conflicts(&repo.loc(), &paths, Some(&base), &ours, &theirs).unwrap();
        assert_eq!(
            got,
            [SubmoduleConflict {
                path: "vendor/lib".into(),
                ours_sha: one,
                theirs_sha: two,
            }]
        );
    }

    #[test]
    fn strict_records_stage_list_rejects_a_truncated_record() {
        let sha = "a".repeat(40);
        let output = format!("160000 {sha} 0\tvendor/lib\0{} {sha}", "160000");
        assert!(parse_stage_gitlinks(&output).is_err());
    }

    #[test]
    fn strict_records_stage_list_rejects_a_bad_mode_or_oid() {
        let sha = "a".repeat(40);
        assert!(parse_stage_gitlinks(&format!("16x000 {sha} 0\tvendor/lib\0")).is_err());
        assert!(parse_stage_gitlinks("160000 short 0\tvendor/lib\0").is_err());
    }

    #[test]
    fn strict_records_raw_diff_rejects_a_header_without_its_path() {
        let output = ":100644 160000 0000000 bbbbbbb A\0";
        assert!(parse_raw_diffs(output).is_err());
    }

    #[test]
    fn strict_records_stage_list_keeps_only_gitlinks() {
        let sha1 = "a".repeat(40);
        let sha256 = "b".repeat(64);
        let output = format!(
            "100644 {sha1} 0\ttext.txt\0{gitlink_mode} {sha256} 0\tvendor/lib\0",
            gitlink_mode = "160000"
        );
        let got = parse_stage_gitlinks(&output).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got["vendor/lib"], sha256);
    }

    #[test]
    fn strict_records_stage_list_accepts_the_trailing_terminator() {
        let sha = "a".repeat(40);
        let output = format!("160000 {sha} 0\tvendor/lib\0");
        let got = parse_stage_gitlinks(&output).unwrap();
        assert_eq!(got["vendor/lib"], sha);
    }

    #[test]
    fn dirty_from_outputs_joins_complete_spaced_submodule_path() {
        let sha = "a".repeat(40);
        let submodule = format!(" {sha} vendor/my lib\n");
        assert!(!dirty_from_outputs(&submodule, " M other.txt\0").unwrap());
        assert!(dirty_from_outputs(&submodule, " M vendor/my lib/tracked.txt\0").unwrap());
        assert!(dirty_from_outputs(&submodule, "?? vendor/my lib/new.txt\0").unwrap());
    }
}
