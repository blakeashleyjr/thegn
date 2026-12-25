//! Low-level git plumbing for the local merge queue ("fold-actor"): object-DB
//! merges and atomic ref updates that touch no working tree. `merge-tree`
//! computes a real 3-way merge and writes the result tree directly to the object
//! database, so N worktree branches can be folded against a moving `main` tip
//! entirely in the object DB — no checkout, no shared index contention.
//!
//! These are the seams `thegn-core::fold` drives through a thin adapter; the
//! fold *algorithm* lives in core (pure, gated tests), the *I/O* lives here.

use super::{GitBackend, gpg_args, run, run_background_commit_stdin, run_w};
use anyhow::{Context, Result};
use std::fmt::Write as _;
use thegn_core::fold::{Author, CommitMeta};
use thegn_core::git_operand as op;
use thegn_core::remote::GitLoc;

/// Outcome of `git merge-tree --write-tree`. Both arms carry the written tree
/// oid — git writes the (conflict-marked) tree even when conflicts occur, but
/// the fold engine only commits the `Clean` ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeTreeOutcome {
    Clean { tree: String },
    Conflict { tree: String, paths: Vec<String> },
}

/// Result of a CAS `update-ref` that exited non-zero, after re-reading the ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasOutcome {
    Advanced,
    /// The ref exists but no longer points at the expected old oid.
    Moved {
        actual: String,
    },
    /// A source ref in a fenced update no longer names its captured object.
    SourceMoved {
        name: String,
        actual: String,
    },
    /// A source ref in a fenced update disappeared.
    SourceMissing {
        name: String,
    },
    /// The ref does not exist.
    Missing,
    /// Unclassifiable (lock error, unreadable ref, still at `old`, ...). Callers
    /// must fail closed.
    Other(String),
}

/// What re-reading the ref after a failed CAS showed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RefRead {
    At(String),
    Missing,
    Unknown,
}

/// Pure classification of a failed CAS from the ref re-read. Only a ref that
/// provably points somewhere other than `old` is `Moved`; if it still points at
/// `old` the failure was something else (lock, permissions) and is `Other`.
fn classify_cas_failure(reread: &RefRead, old: &str, stderr: &str) -> CasOutcome {
    match reread {
        RefRead::At(actual) if is_object_id(actual) && actual != old => CasOutcome::Moved {
            actual: actual.clone(),
        },
        RefRead::Missing => CasOutcome::Missing,
        _ => CasOutcome::Other(stderr.to_string()),
    }
}

/// Pseudo-refs whose presence means `git commit` would conclude an in-progress
/// operation rather than record a plain snapshot.
const SEQUENCER_PSEUDO_REFS: [&str; 3] = ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD"];

/// Host-automatic fold plumbing never runs repository hooks. Local commands
/// get the shared fsmonitor override from `util::git_cmd`; user-invoked commits
/// keep their hooks.
fn fenced<'a>(loc: &GitLoc, args: &[&'a str]) -> Vec<&'a str> {
    super::read_argv(loc, args)
}

/// Run git capturing the raw exit code plus both streams. `merge-tree` exits 1
/// on conflicts and `update-ref` exits 1 on a CAS mismatch — both are normal
/// outcomes, not errors, so the shared [`run`]/[`run_w`] helpers (which bail on
/// any non-zero status) can't express them. Stdout is decoded strictly: a
/// non-UTF-8 byte is an error, never a lossy substitution.
fn run_status(loc: &GitLoc, args: &[&str]) -> Result<(i32, String, String)> {
    if let Some(b) = crate::bridge::for_loc(loc) {
        let mut argv: Vec<String> = vec!["git".into(), "-C".into(), loc.path()];
        argv.extend(args.iter().map(|s| s.to_string()));
        let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
        let r = b.exec(&refs, None, &[])?;
        return Ok((
            r.exit,
            super::decode_strict(r.stdout_bytes()?, args)?,
            r.stderr,
        ));
    }
    // Bound the local path so a ref lock held by a crashed process or a hung
    // NFS mount can't hang the merge-queue fold actor forever (merge-tree /
    // update-ref are local object-DB/ref ops that should finish in ms). The
    // exit-code-as-data semantics are unaffected: `output_bounded` only errors on
    // spawn failure or timeout, never on a non-zero exit.
    let out = super::output_bounded(loc.git_command(&fenced(loc, args)), args)
        .with_context(|| format!("git {}", args.join(" ")))?;
    // Stdout is data (conflicted paths, object ids): decode it strictly so a
    // non-UTF-8 path errors instead of becoming a U+FFFD string that names a
    // different file. Stderr is diagnostic text only and may stay lossy.
    Ok((
        out.status.code().unwrap_or(-1),
        super::decode_strict(out.stdout, args)?,
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

/// A git object id is 40 (SHA-1) or 64 (SHA-256) hex chars. Validate a parsed
/// `merge-tree` tree oid before handing it to `commit-tree`: a truncated or
/// garbled output (lossy SSH/bridge transport) would otherwise flow downstream
/// as a bogus tree, failing deep inside `commit-tree` with an opaque "not a
/// valid object" and potentially leaving the fold wedged. Reject it loudly here.
fn is_object_id(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A ref name a plumbing ref update may write or verify: a safe operand that is
/// fully qualified under `refs/`. `git update-ref` resolves any other name
/// against the top of the gitdir, so `HEAD` would move whichever branch is
/// checked out and names such as `ORIG_HEAD`, `MERGE_HEAD` or `packed-refs`
/// address gitdir files that are not branches at all.
fn qualified_ref(name: &str) -> Result<&str> {
    let name = op::revision(name)?;
    anyhow::ensure!(
        name.starts_with("refs/"),
        "refusing ref update: {name:?} is not a fully-qualified ref under refs/"
    );
    Ok(name)
}

/// Refuse a symbolic ref before a CAS starts. This preflight gives a clear
/// error; the no-deref update itself remains the atomic fence, so replacing the
/// ref with a symbolic one after this check cannot advance its referent.
fn ensure_direct_ref(loc: &GitLoc, name: &str) -> Result<()> {
    let (code, _out, stderr) = run_status(loc, &["symbolic-ref", "--quiet", name])?;
    match code {
        0 => anyhow::bail!(
            "refusing ref update: {name} is a symbolic ref; only direct refs are updated"
        ),
        1 => Ok(()),
        _ => anyhow::bail!(
            "refusing ref update: could not check whether {name} is symbolic: {}",
            stderr.trim()
        ),
    }
}

/// Parse a command that must return exactly one object id, optionally followed
/// by Git's conventional final line feed.
fn parse_object_id_output(stdout: &str, command: &str) -> Result<String> {
    let oid = stdout.strip_suffix('\n').unwrap_or(stdout);
    if !is_object_id(oid) {
        anyhow::bail!("git {command} returned invalid object id output: {stdout:?}");
    }
    Ok(oid.to_string())
}

/// Parse `git log -z`'s six NUL-separated commit fields. The final NUL is the
/// record terminator; requiring it makes a truncated final record an error.
/// Repository-controlled strings can contain every other byte without moving
/// a field boundary.
fn parse_commit_metas(out: &str) -> Result<Vec<CommitMeta>> {
    parse_commit_metas_with_limits(
        out,
        thegn_core::gitrefs::MAX_GIT_OUTPUT_BYTES,
        thegn_core::gitrefs::MAX_GIT_FIELD_BYTES,
    )
}

fn parse_commit_metas_with_limits(
    out: &str,
    max_output: usize,
    max_field: usize,
) -> Result<Vec<CommitMeta>> {
    thegn_core::gitrefs::check_git_output(out, max_output, max_field)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if out.is_empty() {
        return Ok(Vec::new());
    }
    if !out.ends_with('\0') {
        anyhow::bail!("git log commit metadata is missing its final NUL record terminator");
    }
    let mut fields: Vec<&str> = out.split('\0').collect();
    fields.pop();
    if !fields.len().is_multiple_of(6) {
        anyhow::bail!(
            "git log commit metadata has {} fields, expected a multiple of 6",
            fields.len()
        );
    }

    let mut commits = Vec::with_capacity(fields.len() / 6);
    let mut seen = std::collections::HashSet::with_capacity(fields.len() / 6);
    for record in fields.as_chunks::<6>().0 {
        let oid = record[0];
        if !is_object_id(oid) {
            anyhow::bail!("git log returned invalid commit object id: {oid:?}");
        }
        if !seen.insert(oid) {
            anyhow::bail!("git log returned duplicate commit object id: {oid}");
        }
        let parents = record[1];
        let parent_ids: Vec<&str> = parents.split_ascii_whitespace().collect();
        if parent_ids.iter().any(|p| !is_object_id(p)) {
            anyhow::bail!("git log returned invalid parent object ids for {oid}");
        }
        let parent = parent_ids.first().copied().unwrap_or("");
        let date = record[4];
        if date.is_empty() || date.bytes().any(|byte| byte.is_ascii_whitespace()) {
            anyhow::bail!("git log returned invalid author date for {oid}: {date:?}");
        }
        commits.push(CommitMeta {
            oid: oid.to_string(),
            parent: parent.to_string(),
            parents: parent_ids
                .iter()
                .map(|parent| (*parent).to_string())
                .collect(),
            // `-z` replaces the usual pretty-format record newline with NUL.
            // Restore it so this matches `git log -1 --format=%B <oid>`.
            message: format!("{}\n", record[5]),
            author: Author {
                name: record[2].to_string(),
                email: record[3].to_string(),
                date: date.to_string(),
            },
        });
    }
    Ok(commits)
}

/// Parse `git merge-base`'s status-coded result. Exit 1 means no common
/// ancestor; successful but malformed output is protocol corruption.
fn parse_merge_base(code: i32, stdout: &str, stderr: &str) -> Result<Option<String>> {
    match code {
        0 => parse_object_id_output(stdout, "merge-base").map(Some),
        1 => Ok(None),
        _ => anyhow::bail!("git merge-base failed: {}", stderr.trim()),
    }
}

/// Parse a `git merge-tree --write-tree --name-only -z` result. Exit 0 =
/// clean, 1 = conflicts, >1 = genuine failure. Shared by
/// [`PlumbingOps::merge_tree`] and [`PlumbingOps::merge_tree_base`].
///
/// A clean merge prints only the tree oid. A conflicted merge prints the tree
/// oid NUL, one NUL-terminated record per conflicted path, an empty record
/// (git always shows messages on conflict), then NUL-terminated informational
/// messages. Every record must be terminated and the empty section separator
/// must be present: a truncated stream is an error rather than a shorter (or
/// cut-short) conflict list that could misreport which paths conflict.
fn parse_merge_tree(code: i32, stdout: &str, stderr: &str) -> Result<MergeTreeOutcome> {
    let (tree_record, rest) = match stdout.split_once('\0') {
        Some((tree, rest)) => (tree, Some(rest)),
        None => (stdout, None),
    };
    let tree = tree_record.trim().to_string();
    match code {
        0 => {
            if !is_object_id(&tree) {
                anyhow::bail!(
                    "merge-tree: invalid tree oid {tree:?} (stderr: {})",
                    stderr.trim()
                );
            }
            Ok(MergeTreeOutcome::Clean { tree })
        }
        1 => {
            if !is_object_id(&tree) {
                anyhow::bail!(
                    "merge-tree: invalid tree oid {tree:?} on conflict (stderr: {})",
                    stderr.trim()
                );
            }
            let Some(mut rest) = rest else {
                anyhow::bail!(
                    "merge-tree: truncated conflict output: tree oid is not NUL-terminated"
                );
            };
            let mut paths = Vec::new();
            loop {
                let Some((record, tail)) = rest.split_once('\0') else {
                    anyhow::bail!(
                        "merge-tree: truncated conflict output: path list is missing its \
                         NUL terminator or section separator"
                    );
                };
                rest = tail;
                if record.is_empty() {
                    break; // section separator: informational messages follow
                }
                paths.push(record.to_string());
            }
            if !rest.is_empty() && !rest.ends_with('\0') {
                anyhow::bail!(
                    "merge-tree: truncated conflict output: informational messages are not \
                     NUL-terminated"
                );
            }
            Ok(MergeTreeOutcome::Conflict { tree, paths })
        }
        _ => anyhow::bail!("git merge-tree failed: {}", stderr.trim()),
    }
}

pub trait PlumbingOps: GitBackend {
    /// Resolve a rev to a full object id (`git rev-parse <rev>`).
    fn rev_parse(&self, loc: &GitLoc, rev: &str) -> Result<String> {
        let rev = op::revision(rev)?;
        parse_object_id_output(&run(loc, &["rev-parse", rev])?, "rev-parse")
    }

    /// Fold `theirs` onto `ours` in the object DB. `--write-tree` (git ≥ 2.38)
    /// finds the merge base itself, performs a real 3-way merge, and writes the
    /// result tree — nothing else is touched. `--name-only -z` makes the
    /// conflicted-file section a NUL-delimited path list (robust to spaces).
    /// Exit 0 = clean, 1 = conflicts, >1 = genuine failure.
    fn merge_tree(&self, loc: &GitLoc, ours: &str, theirs: &str) -> Result<MergeTreeOutcome> {
        self.merge_tree_with_config(loc, &[], ours, theirs)
    }

    /// Fold with explicit Git config overrides placed before the command.
    fn merge_tree_with_config(
        &self,
        loc: &GitLoc,
        config: &[String],
        ours: &str,
        theirs: &str,
    ) -> Result<MergeTreeOutcome> {
        let (ours, theirs) = (op::revision(ours)?, op::revision(theirs)?);
        let mut args = Vec::with_capacity(config.len() * 2 + 6);
        for item in config {
            args.push("-c".to_string());
            args.push(item.clone());
        }
        args.extend([
            "merge-tree".into(),
            "--write-tree".into(),
            "--name-only".into(),
            "-z".into(),
            ours.into(),
            theirs.into(),
        ]);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, stdout, stderr) = run_status(loc, &refs)?;
        parse_merge_tree(code, &stdout, &stderr)
    }

    /// Resolve the gitlink-specific metadata for paths returned by a
    /// conflicted merge-tree result. Keeping this forwarding seam here lets
    /// the fold host enrich a conflict without teaching core how to run git.
    fn submodule_conflicts_for_paths(
        &self,
        loc: &GitLoc,
        paths: &[String],
        base: Option<&str>,
        ours: &str,
        theirs: &str,
    ) -> Result<Vec<thegn_core::submodule::SubmoduleConflict>> {
        GitBackend::submodule_conflicts(self, loc, paths, base, ours, theirs)
    }

    /// Create a commit object from an existing tree (`git commit-tree`). The
    /// message rides stdin to dodge arg-length/quoting limits. Unsigned, ambient
    /// author — the historical default; `merge`/`squash`/`rebase` land through
    /// [`commit_tree_opts`](Self::commit_tree_opts).
    fn commit_tree(&self, loc: &GitLoc, tree: &str, parents: &[&str], msg: &str) -> Result<String> {
        self.commit_tree_opts(loc, tree, parents, msg, false, None)
    }

    /// [`commit_tree`](Self::commit_tree) with two policy knobs:
    ///
    /// - `sign` ⇒ pass `-S` (honoring the active identity's `gpg.format` /
    ///   `user.signingkey`). Signing is **non-interactive**: the dedicated
    ///   background-commit runner closes the message pipe, exposes no tty /
    ///   askpass/display surface, and bounds the operation. It reaps Git on all
    ///   platforms and kills its isolated process group on Unix. The caller
    ///   classifies failure as infrastructure, never a bad branch.
    /// - `author` ⇒ preserve the original author (name/email/date) while the
    ///   committer stays the ambient identity — how a `rebase` land keeps
    ///   authorship, exactly like `git rebase`.
    fn commit_tree_opts(
        &self,
        loc: &GitLoc,
        tree: &str,
        parents: &[&str],
        msg: &str,
        sign: bool,
        author: Option<&Author>,
    ) -> Result<String> {
        let tree = op::revision(tree)?;
        let mut args: Vec<&str> = vec!["commit-tree", tree];
        for p in parents {
            op::revision(p)?;
            args.push("-p");
            args.push(p);
        }
        if sign {
            args.push("-S");
        }
        let mut env: Vec<(&str, &str)> = Vec::new();
        if let Some(a) = author {
            if !a.name.is_empty() {
                env.push(("GIT_AUTHOR_NAME", a.name.as_str()));
            }
            if !a.email.is_empty() {
                env.push(("GIT_AUTHOR_EMAIL", a.email.as_str()));
            }
            if !a.date.is_empty() {
                env.push(("GIT_AUTHOR_DATE", a.date.as_str()));
            }
        }
        parse_object_id_output(
            &run_background_commit_stdin(loc, &env, &args, msg.as_bytes())?,
            "commit-tree",
        )
    }

    /// [`merge_tree`](Self::merge_tree) with an **explicit** merge base
    /// (`--merge-base <base>`): a plumbing cherry-pick that replays exactly
    /// `theirs`'s delta (`base..theirs`) onto `ours`. Powers the `rebase` land.
    fn merge_tree_base(
        &self,
        loc: &GitLoc,
        base: &str,
        ours: &str,
        theirs: &str,
    ) -> Result<MergeTreeOutcome> {
        self.merge_tree_base_with_config(loc, &[], base, ours, theirs)
    }

    fn merge_tree_base_with_config(
        &self,
        loc: &GitLoc,
        config: &[String],
        base: &str,
        ours: &str,
        theirs: &str,
    ) -> Result<MergeTreeOutcome> {
        let (base, ours, theirs) = (
            op::revision(base)?,
            op::revision(ours)?,
            op::revision(theirs)?,
        );
        let mut args = Vec::with_capacity(config.len() * 2 + 8);
        for item in config {
            args.push("-c".to_string());
            args.push(item.clone());
        }
        args.extend([
            "merge-tree".into(),
            "--write-tree".into(),
            "--merge-base".into(),
            base.into(),
            "--name-only".into(),
            "-z".into(),
            ours.into(),
            theirs.into(),
        ]);
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, stdout, stderr) = run_status(loc, &refs)?;
        parse_merge_tree(code, &stdout, &stderr)
    }

    /// Merge base of two commits (`git merge-base`). `Ok(None)` when they are
    /// unrelated (exit 1 with no output), distinct from a genuine failure.
    fn merge_base(&self, loc: &GitLoc, a: &str, b: &str) -> Result<Option<String>> {
        let (a, b) = (op::revision(a)?, op::revision(b)?);
        let (code, stdout, stderr) = run_status(loc, &["merge-base", a, b])?;
        parse_merge_base(code, &stdout, &stderr)
    }

    /// Commits in `base_excl..tip`, ancestor-first (`git log --reverse`), each
    /// with its first parent, full message, and author — the replay list for a
    /// `rebase` land and the `{subjects}` source for a `land_message`.
    fn commits(&self, loc: &GitLoc, base_excl: &str, tip: &str) -> Result<Vec<CommitMeta>> {
        let (base_excl, tip) = (op::revision(base_excl)?, op::revision(tip)?);
        let fmt = "%H%x00%P%x00%an%x00%ae%x00%aI%x00%B";
        let range = format!("{base_excl}..{tip}");
        // Strict decode: a lossy read would replay a non-UTF-8 author name
        // with U+FFFD substitutions on a rebase land, rewriting history.
        // `--no-show-signature`: an ambient `log.showSignature` prints the
        // signer's verification text on stdout ahead of each signed commit,
        // which would corrupt the NUL framing below.
        // The trailing `--` pins the range as a revision: without it git falls
        // back to reading an unresolvable range as a pathspec when a worktree
        // file has that name, and lists `HEAD`'s history instead of failing.
        let out = super::run_text_strict(
            loc,
            &[
                "log",
                "--no-show-signature",
                "--reverse",
                "-z",
                &format!("--format={fmt}"),
                &range,
                "--",
            ],
        )?;
        parse_commit_metas(&out)
    }

    /// Atomically advance a (fully-qualified) ref only if it still points at
    /// `old` — `git update-ref <ref> <new> <old>`. A mismatch means `main` moved
    /// under the fold; that's a normal "re-fold" signal returned as `Ok(false)`,
    /// distinct from a genuine lock/ref error which is `Err`. Failure is
    /// classified by re-reading the ref ([`PlumbingOps::update_ref_cas_outcome`]),
    /// never by matching git's locale/version-dependent stderr; anything that is
    /// not provably "moved" fails closed as `Err`.
    fn update_ref_cas(&self, loc: &GitLoc, name: &str, new: &str, old: &str) -> Result<bool> {
        match self.update_ref_cas_outcome(loc, name, new, old)? {
            CasOutcome::Advanced => Ok(true),
            CasOutcome::Moved { .. } => Ok(false),
            CasOutcome::SourceMoved { .. } => Ok(false),
            CasOutcome::SourceMissing { name } => {
                anyhow::bail!("git update-ref source {name} failed: ref no longer exists")
            }
            CasOutcome::Missing => {
                anyhow::bail!("git update-ref {name} failed: ref no longer exists")
            }
            CasOutcome::Other(msg) => anyhow::bail!("git update-ref {name} failed: {msg}"),
        }
    }

    /// Typed form of [`PlumbingOps::update_ref_cas`]. On a non-zero exit the ref
    /// is re-read (`rev-parse --verify --quiet`, exit-code based) to tell a lost
    /// race from a missing ref or an unrelated failure.
    fn update_ref_cas_outcome(
        &self,
        loc: &GitLoc,
        name: &str,
        new: &str,
        old: &str,
    ) -> Result<CasOutcome> {
        let (name, new, old) = (qualified_ref(name)?, op::revision(new)?, op::revision(old)?);
        ensure_direct_ref(loc, name)?;
        let (code, _out, stderr) = run_status(loc, &["update-ref", "--no-deref", name, new, old])?;
        if code == 0 {
            return Ok(CasOutcome::Advanced);
        }
        let reread = match run_status(loc, &["rev-parse", "--verify", "--quiet", name]) {
            Ok((0, out, _)) => RefRead::At(out.trim().to_string()),
            Ok((1, _, _)) => RefRead::Missing,
            _ => RefRead::Unknown,
        };
        Ok(classify_cas_failure(&reread, old, stderr.trim()))
    }

    /// Verify all captured source refs and advance the target in one Git ref
    /// transaction. Git commits none of the updates if any verify fails.
    fn update_ref_cas_with_sources(
        &self,
        loc: &GitLoc,
        target: &str,
        new: &str,
        old: &str,
        sources: &[(String, String)],
    ) -> Result<CasOutcome> {
        let target = qualified_ref(target)?;
        // Refuse an unqualified source before anything is resolved or written.
        for (name, _) in sources {
            qualified_ref(name)?;
        }
        // Resolve revision expressions once so a failed transaction can
        // distinguish our requested value from an unrelated target move.
        let new = self.rev_parse(loc, new)?;
        let old = op::revision(old)?;
        ensure_direct_ref(loc, target)?;
        for (name, _) in sources {
            ensure_direct_ref(loc, name)?;
        }
        let mut transaction = String::from("start\n");
        for (name, oid) in sources {
            let name = qualified_ref(name)?;
            let oid = op::revision(oid)?;
            // A plain `verify` follows symbolic refs. A no-deref self-update
            // atomically checks the resolved oid and makes a raced-in symbolic
            // source a direct ref at that oid, never advancing its referent.
            writeln!(transaction, "option no-deref").expect("writing to String cannot fail");
            writeln!(transaction, "update {name} {oid} {oid}")
                .expect("writing to String cannot fail");
        }
        writeln!(transaction, "option no-deref").expect("writing to String cannot fail");
        writeln!(transaction, "update {target} {new} {old}\nprepare\ncommit")
            .expect("writing to String cannot fail");
        let args = fenced(loc, &["update-ref", "--stdin"]);
        match super::output_bounded_with_input(
            loc.git_command(&args),
            &["update-ref", "--stdin"],
            Some(transaction.as_bytes()),
            super::git_read_timeout(),
        )
        .map(|output| {
            if !output.status.success() {
                anyhow::bail!(
                    "git update-ref --stdin failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        })
        .and_then(|result| result)
        {
            Ok(_) => Ok(CasOutcome::Advanced),
            Err(error) => {
                // The transaction error itself is locale-dependent; classify
                // only by exact ref reads and fail closed otherwise.
                let target_read = run_status(loc, &["rev-parse", "--verify", "--quiet", target]);
                // A target already at `new` is ambiguous: the read timeout may
                // have killed `update-ref --stdin` after it committed our own
                // update. Reporting that as a lost race (or a moved source,
                // whose verify already passed) would re-fold over a land that
                // succeeded, so fail closed instead.
                if matches!(&target_read, Ok((0, actual, _)) if actual.trim() == new) {
                    return Ok(CasOutcome::Other(format!(
                        "{target} is already at the new value {new} after a failed transaction; \
                         the update may have committed ({error:#})"
                    )));
                }
                for (name, expected) in sources {
                    let name = op::revision(name)?;
                    let expected = op::revision(expected)?;
                    match run_status(loc, &["rev-parse", "--verify", "--quiet", name]) {
                        Ok((0, actual, _))
                            if is_object_id(actual.trim()) && actual.trim() != expected =>
                        {
                            return Ok(CasOutcome::SourceMoved {
                                name: name.to_owned(),
                                actual: actual.trim().to_owned(),
                            });
                        }
                        Ok((1, _, _)) => {
                            return Ok(CasOutcome::SourceMissing {
                                name: name.to_owned(),
                            });
                        }
                        _ => {}
                    }
                }
                match target_read {
                    Ok((0, actual, _)) if is_object_id(actual.trim()) && actual.trim() != old => {
                        Ok(CasOutcome::Moved {
                            actual: actual.trim().to_owned(),
                        })
                    }
                    Ok((1, _, _)) => Ok(CasOutcome::Missing),
                    _ => Ok(CasOutcome::Other(format!("{error:#}"))),
                }
            }
        }
    }

    /// Snapshot uncommitted worktree work into a commit so `merge-tree` (which
    /// needs committed trees) can fold it. Returns the new branch tip, or `None`
    /// when the worktree is clean (caller folds the existing branch tip).
    /// `--no-verify` skips hooks — this is an automated snapshot, not a user
    /// commit.
    ///
    /// `override_gpg` threads `[git] override_gpg` through: a background snapshot
    /// commit inheriting an ambient `commit.gpgSign = true` would otherwise stall
    /// on a pinentry prompt (the fold-actor runs headless). With it set, the
    /// commit is created with signing disabled via `-c commit.gpgSign=false`,
    /// exactly like every other background history operation.
    fn snapshot_worktree(
        &self,
        loc: &GitLoc,
        msg: &str,
        override_gpg: bool,
    ) -> Result<Option<String>> {
        // Check before the clean fast path too: integration passes clean
        // candidates' existing tips on for folding, and an operation in
        // progress still makes that admission unsafe.
        ensure_no_sequencer_operation(loc)?;
        if !self.is_dirty(loc)? {
            return Ok(None);
        }
        let _txn = if !loc.is_remote() && crate::bridge::for_loc(loc).is_none() {
            super::begin_mutation_txn(
                loc,
                &["write-tree", "add", "-A", "commit"],
                super::MUTATION_LOCK_WAIT,
            )?
        } else {
            None
        };
        // Recheck under the mutation lock in case an operation started after
        // the first probe. `read_git_path_checked` checks the exact per-worktree
        // pseudo-ref path; revision parsing could instead resolve a branch or
        // tag with the same name in the shared repository.
        ensure_no_sequencer_operation(loc)?;
        // `write-tree` omits intent-to-add entries and encodes no index flags,
        // so restore the exact index file rather than a tree on failure.
        let index_backup = loc
            .read_git_path_checked("index")
            .context("could not capture the pre-snapshot index state; refusing to stage changes")?;
        let index_tree = run_w(loc, &[], &fenced(loc, &["write-tree"])).context(
            "could not capture the index tree before snapshot; refusing to stage changes",
        )?;
        let index_tree = index_tree.trim();
        let snapshot = (|| {
            run_w(loc, &[], &fenced(loc, &["add", "-A"]))?;
            // `-c commit.gpgSign=false …` must precede the subcommand — prepend it.
            let mut args: Vec<&str> = gpg_args(override_gpg).to_vec();
            args.extend(fenced(loc, &["commit", "--no-verify", "-F", "-"]));
            run_background_commit_stdin(loc, &[("GIT_EDITOR", ":")], &args, msg.as_bytes())?;
            Ok(Some(self.rev_parse(loc, "HEAD")?))
        })();
        match snapshot {
            Ok(tip) => Ok(tip),
            Err(snapshot_error) => {
                let restore = if let Some(bytes) = index_backup.as_deref() {
                    loc.write_git_path("index", bytes)
                        .map_err(anyhow::Error::from)
                } else {
                    run_w(loc, &[], &fenced(loc, &["read-tree", index_tree])).map(|_| ())
                };
                match restore {
                    Ok(()) => Err(snapshot_error),
                    Err(restore_error) => Err(snapshot_error.context(format!(
                        "restoring pre-snapshot index ({index_tree}) also failed ({restore_error:#}); the index may still have snapshot changes staged"
                    ))),
                }
            }
        }
    }
}

fn ensure_no_sequencer_operation(loc: &GitLoc) -> Result<()> {
    for pseudo_ref in SEQUENCER_PSEUDO_REFS {
        let present = loc
            .read_git_path_checked(pseudo_ref)
            .with_context(|| format!("could not check worktree-local {pseudo_ref}"))?
            .is_some();
        anyhow::ensure!(
            !present,
            "refusing to snapshot: {pseudo_ref} exists (an operation is in progress); \
             finish or abort it first"
        );
    }
    Ok(())
}

impl<T: GitBackend + ?Sized> PlumbingOps for T {}

#[cfg(test)]
mod tests {
    use super::super::testutil::{TestRepo, git_in};
    use super::super::{CliGit, GitBackend};
    use super::{
        CasOutcome, MergeTreeOutcome, PlumbingOps, RefRead, classify_cas_failure, fenced,
        is_object_id, parse_commit_metas, parse_commit_metas_with_limits, parse_merge_base,
        parse_merge_tree,
    };
    use std::path::Path;
    use std::process::Command;
    use thegn_core::fold::{Author, CommitMeta};
    use thegn_core::remote::GitLoc;

    #[test]
    fn plumbing_refuses_option_shaped_operands_before_spawn() {
        let repo = TestRepo::new("pl-dash");
        let loc = repo.loc();
        let bad = "--output=/tmp/thegn-injected";
        assert!(CliGit.rev_parse(&loc, bad).is_err());
        assert!(CliGit.merge_base(&loc, bad, "HEAD").is_err());
        assert!(CliGit.merge_tree(&loc, "HEAD", bad).is_err());
        assert!(CliGit.merge_tree_base(&loc, bad, "HEAD", "HEAD").is_err());
        assert!(CliGit.commits(&loc, "HEAD", bad).is_err());
        assert!(CliGit.update_ref_cas(&loc, bad, "HEAD", "HEAD").is_err());
        assert!(CliGit.commit_tree(&loc, bad, &[], "m").is_err());
        assert!(CliGit.commit_tree(&loc, "HEAD", &[bad], "m").is_err());
        assert!(!std::path::Path::new("/tmp/thegn-injected").exists());
    }

    #[test]
    fn merge_tree_with_config_passes_driver_refusal_overrides() {
        let repo = TestRepo::new("pl-merge-driver-refusal");
        ident(&repo.dir);
        repo.commit_file(".gitattributes", "data.txt merge=counter\n", "attrs");
        repo.commit_file("data.txt", "base\n", "seed");
        git_in(&repo.dir, &["checkout", "-q", "-b", "feature"]);
        repo.commit_file("data.txt", "feature\n", "feature edit");
        let theirs = repo.head();
        git_in(&repo.dir, &["checkout", "-q", "main"]);
        repo.commit_file("data.txt", "main\n", "main edit");
        let ours = repo.head();
        let counter = repo.dir.join("driver-count");
        git_in(
            &repo.dir,
            &[
                "config",
                "merge.counter.driver",
                &format!(
                    "printf x >> {}; true %O %A %B %L %P",
                    thegn_core::util::sh_quote(&counter.to_string_lossy())
                ),
            ],
        );
        let result = CliGit
            .merge_tree_with_config(
                &repo.loc(),
                &["merge.counter.driver=false".into()],
                &ours,
                &theirs,
            )
            .unwrap();
        assert!(
            matches!(result, MergeTreeOutcome::Conflict { .. }),
            "{result:?}"
        );
        assert!(
            !counter.exists(),
            "configured custom driver ran despite override"
        );
    }

    #[test]
    fn is_object_id_accepts_sha1_and_sha256_only() {
        assert!(is_object_id(&"a".repeat(40))); // SHA-1
        assert!(is_object_id(&"0".repeat(64))); // SHA-256
        assert!(!is_object_id("")); // empty (truncated output)
        assert!(!is_object_id(&"a".repeat(39))); // one short
        assert!(!is_object_id(&"a".repeat(41))); // one long
        assert!(!is_object_id(&"g".repeat(40))); // non-hex
        assert!(!is_object_id("Already up to date.")); // stray informational line
    }

    /// Ops run through `GitLoc` (the user's real git env), so the repo needs an
    /// identity for `commit-tree`/`commit` to succeed deterministically.
    fn ident(dir: &Path) {
        git_in(dir, &["config", "user.name", "t"]);
        git_in(dir, &["config", "user.email", "t@e"]);
        git_in(dir, &["config", "commit.gpgsign", "false"]);
    }

    fn install_script(path: &Path, marker: &Path) -> bool {
        let script = format!(
            "#!/bin/sh\nprintf x >> {}\nprintf 'token\\n'\n",
            thegn_core::util::sh_quote(&marker.to_string_lossy())
        );
        std::fs::write(path, script).unwrap();
        let status = match Command::new("chmod").arg("+x").arg(path).status() {
            Ok(status) => status,
            Err(_) => return false,
        };
        assert!(status.success(), "chmod failed for {}", path.display());
        true
    }

    fn remove_marker(path: &Path) {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("remove {}: {error}", path.display()),
        }
    }

    #[test]
    fn fenced_argv_disables_fsmonitor_hooks_and_submodule_recursion() {
        // THE-390-S1-S3: the read fence now pins core.fsmonitor=false itself
        // instead of relying only on the shared git command.
        let local = GitLoc::Local(Path::new("/repo").to_path_buf());
        let args = ["update-ref", "--stdin"];
        assert_eq!(
            fenced(&local, &args),
            [
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "submodule.recurse=false",
                "update-ref",
                "--stdin"
            ]
        );

        let provider = GitLoc::provider(vec!["sh".into()], "/remote/repo");
        assert_eq!(fenced(&provider, &args), args);
    }

    #[test]
    fn update_ref_cas_never_runs_reference_transaction_hook() {
        let repo = TestRepo::new("plumb-ref-hook");
        ident(&repo.dir);
        repo.commit_file("f.txt", "one\n", "c0");
        let new = repo.head();
        repo.commit_file("g.txt", "two\n", "c1");
        let old = repo.head();
        let loc = repo.loc();
        let hook = repo.dir.join(".git/hooks/reference-transaction");
        let marker = repo.dir.join("rt-fired");
        if !install_script(&hook, &marker) {
            return;
        }

        git_in(&repo.dir, &["update-ref", "refs/heads/probe", "HEAD"]);
        assert!(marker.exists(), "plain update-ref is the positive control");
        remove_marker(&marker);

        assert!(
            CliGit
                .update_ref_cas(&loc, "refs/heads/main", &new, &old)
                .unwrap()
        );
        assert_eq!(repo.out(&["rev-parse", "refs/heads/main"]), new);
        assert!(!marker.exists(), "fenced update-ref ran the reference hook");
    }

    #[test]
    fn update_ref_cas_with_sources_never_runs_reference_transaction_hook() {
        let repo = TestRepo::new("plumb-ref-sources-hook");
        ident(&repo.dir);
        repo.commit_file("f.txt", "one\n", "c0");
        let source_oid = repo.head();
        git_in(&repo.dir, &["branch", "side"]);
        repo.commit_file("g.txt", "two\n", "c1");
        let old = repo.head();
        let loc = repo.loc();
        let hook = repo.dir.join(".git/hooks/reference-transaction");
        let marker = repo.dir.join("rt-fired");
        if !install_script(&hook, &marker) {
            return;
        }

        git_in(&repo.dir, &["update-ref", "refs/heads/probe", "HEAD"]);
        assert!(marker.exists(), "plain update-ref is the positive control");
        remove_marker(&marker);

        let outcome = CliGit
            .update_ref_cas_with_sources(
                &loc,
                "refs/heads/main",
                &source_oid,
                &old,
                &[("refs/heads/side".into(), source_oid.clone())],
            )
            .unwrap();
        assert_eq!(outcome, CasOutcome::Advanced);
        assert_eq!(repo.out(&["rev-parse", "refs/heads/main"]), source_oid);
        assert!(
            !marker.exists(),
            "fenced ref transaction ran the reference hook"
        );
    }

    #[test]
    fn snapshot_worktree_never_runs_post_commit_or_fsmonitor() {
        let repo = TestRepo::new("plumb-snapshot-hook");
        ident(&repo.dir);
        repo.commit_file("f.txt", "one\n", "c0");
        let loc = repo.loc();
        let hook_marker = repo.dir.join("pc-fired");
        let fsmonitor_marker = repo.dir.join("fsm-fired");
        let hook = repo.dir.join(".git/hooks/post-commit");
        if !install_script(&hook, &hook_marker) {
            return;
        }
        let fsmonitor_script = repo.dir.join("fsmonitor.sh");
        if !install_script(&fsmonitor_script, &fsmonitor_marker) {
            return;
        }

        git_in(
            &repo.dir,
            &[
                "config",
                "core.fsmonitor",
                &format!(
                    "sh {}",
                    thegn_core::util::sh_quote(&fsmonitor_script.to_string_lossy())
                ),
            ],
        );
        // `git_in` goes through `util::git_cmd`, which fences fsmonitor off
        // (THE-225), so the positive control must be a plain Git invocation.
        let plain = Command::new("git") // plain-git-control: THE-225 positive control
            .arg("-C")
            .arg(&repo.dir)
            .args(["status", "--short"])
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .status()
            .unwrap();
        assert!(plain.success(), "plain git status failed: {plain}");
        assert!(
            fsmonitor_marker.exists(),
            "plain status is the fsmonitor positive control"
        );
        remove_marker(&fsmonitor_marker);
        git_in(
            &repo.dir,
            &["commit", "--allow-empty", "-q", "-m", "control"],
        );
        assert!(
            hook_marker.exists(),
            "plain commit is the post-commit positive control"
        );
        remove_marker(&hook_marker);
        remove_marker(&fsmonitor_marker);

        std::fs::write(repo.dir.join("f.txt"), "edited\n").unwrap();
        let snapshot = CliGit
            .snapshot_worktree(&loc, "snap", true)
            .unwrap()
            .expect("dirty snapshot commit");
        assert_eq!(repo.head(), snapshot);
        assert!(!hook_marker.exists(), "snapshot ran the post-commit hook");
        assert!(
            !fsmonitor_marker.exists(),
            "snapshot ran the fsmonitor command"
        );
    }

    #[test]
    fn rev_parse_matches_head() {
        let repo = TestRepo::new("plumb-revparse");
        ident(&repo.dir);
        repo.commit_file("f.txt", "one\n", "c0");
        let loc = repo.loc();
        assert_eq!(CliGit.rev_parse(&loc, "HEAD").unwrap(), repo.head());
    }

    #[test]
    fn rev_parse_rejects_multiple_successful_records() {
        let repo = TestRepo::new("plumb-revparse-range");
        ident(&repo.dir);
        repo.commit_file("f.txt", "one\n", "c0");
        repo.commit_file("g.txt", "two\n", "c1");
        let loc = repo.loc();
        assert!(CliGit.rev_parse(&loc, "HEAD~1..HEAD").is_err());
    }

    #[test]
    fn commits_nul_framing_contains_hostile_metadata_to_its_record() {
        let repo = TestRepo::new("plumb-commits-nul");
        ident(&repo.dir);
        repo.commit_file("base.txt", "base\n", "base");
        let base = repo.head();
        git_in(&repo.dir, &["checkout", "-q", "-b", "main-side"]);
        repo.commit_file("main.txt", "main\n", "unrelated main commit");
        let unrelated = repo.head();
        git_in(&repo.dir, &["checkout", "-q", &base]);
        git_in(&repo.dir, &["checkout", "-q", "-b", "feature"]);

        let name = "author\u{1f}name";
        git_in(&repo.dir, &["config", "user.name", name]);
        let message = format!(
            "subject\n\nx\u{1e}{unrelated}\u{1f}{base}\u{1f}forged\u{1f}forged@example.test\u{1f}2020-01-01T00:00:00+00:00\u{1f}forged-message"
        );
        std::fs::write(repo.dir.join("feature.txt"), "feature\n").unwrap();
        git_in(&repo.dir, &["add", "feature.txt"]);
        let output = thegn_core::util::git_cmd(&repo.dir)
            .args(["commit", "-q", "-m", &message])
            .env("GIT_AUTHOR_NAME", name)
            .env("GIT_AUTHOR_EMAIL", "author@example.test")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git commit failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let tip = repo.head();
        let loc = repo.loc();
        let commits = CliGit.commits(&loc, &base, &tip).unwrap();

        assert_eq!(commits.len(), 1);
        let commit = &commits[0];
        assert_eq!(commit.oid, tip);
        assert_eq!(commit.parent, base);
        assert_eq!(commit.author.name, name);
        assert_eq!(commit.author.email, "author@example.test");
        assert_eq!(
            commit.author.date,
            repo.out(&["show", "-s", "--format=%aI", &tip])
        );
        assert!(!commits.iter().any(|commit| commit.oid == unrelated));

        let expected_message = thegn_core::util::git_cmd(&repo.dir)
            .args(["log", "-1", "--format=%B", &tip])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap();
        assert!(expected_message.status.success());
        assert_eq!(
            commit.message,
            String::from_utf8_lossy(&expected_message.stdout).into_owned()
        );
    }

    /// Regression: `log.showSignature = true` makes `git log` print the signer's
    /// verification output on stdout ahead of each signed commit, even with a
    /// custom `--format`, which corrupted the NUL-framed replay list.
    #[cfg(unix)]
    #[test]
    fn commits_ignore_ambient_log_show_signature() {
        let repo = TestRepo::new("plumb-commits-showsig");
        ident(&repo.dir);
        repo.commit_file("base.txt", "base\n", "base");
        let base = repo.head();
        let tree = repo.out(&["rev-parse", "HEAD^{tree}"]);
        let raw = format!(
            "tree {tree}\nparent {base}\nauthor t <t@e> 1700000000 +0000\n\
             committer t <t@e> 1700000000 +0000\n\
             gpgsig -----BEGIN PGP SIGNATURE-----\n \n garbage\n -----END PGP SIGNATURE-----\n\n\
             signed\n"
        );
        let raw_path = repo.dir.join("raw-commit");
        std::fs::write(&raw_path, raw).unwrap();
        let signed = repo.out(&[
            "hash-object",
            "-t",
            "commit",
            "-w",
            &raw_path.to_string_lossy(),
        ]);
        git_in(&repo.dir, &["update-ref", "refs/heads/main", &signed]);
        let signer = repo.dir.join("fake-gpg.sh");
        std::fs::write(
            &signer,
            "#!/bin/sh\necho 'gpg: injected verification line' >&2\nexit 1\n",
        )
        .unwrap();
        assert!(
            Command::new("chmod")
                .arg("+x")
                .arg(&signer)
                .status()
                .expect("chmod is available on Unix")
                .success(),
            "making the fake signer executable must succeed"
        );
        git_in(
            &repo.dir,
            &["config", "gpg.program", &signer.to_string_lossy()],
        );
        git_in(&repo.dir, &["config", "log.showSignature", "true"]);

        let commits = CliGit.commits(&repo.loc(), &base, &signed).unwrap();
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].oid, signed);
        assert_eq!(commits[0].parent, base);
        assert_eq!(commits[0].message, "signed\n\n");
    }

    /// Regression: `git log <range>` without a trailing `--` reads a range it
    /// cannot resolve as a pathspec when a file of that name exists, so a
    /// missing base returned `HEAD`'s unrelated history as the replay list.
    #[test]
    fn commits_never_reads_an_unresolvable_range_as_a_pathspec() {
        let repo = TestRepo::new("plumb-commits-pathspec");
        ident(&repo.dir);
        repo.commit_file("base.txt", "base\n", "base");
        // A tracked file named exactly like the range `commits` builds.
        repo.commit_file("gone..HEAD", "decoy\n", "decoy named like a range");
        let loc = repo.loc();
        assert!(CliGit.rev_parse(&loc, "gone").is_err());

        let listed = CliGit.commits(&loc, "gone", "HEAD");
        assert!(
            listed.is_err(),
            "an unresolvable base must fail, not list path history: {listed:?}"
        );
    }

    /// Regression: the CAS ref updates accepted any revision-shaped name, so
    /// `HEAD` was dereferenced and moved the checked-out branch.
    #[test]
    fn ref_updates_refuse_names_outside_the_refs_namespace() {
        let repo = TestRepo::new("plumb-cas-unqualified");
        ident(&repo.dir);
        repo.commit_file("f.txt", "one\n", "c0");
        let older = repo.head();
        repo.commit_file("g.txt", "two\n", "c1");
        let tip = repo.head();
        git_in(&repo.dir, &["branch", "side"]);
        let loc = repo.loc();

        for name in ["HEAD", "ORIG_HEAD", "main", "packed-refs"] {
            assert!(
                CliGit
                    .update_ref_cas_outcome(&loc, name, &older, &tip)
                    .is_err(),
                "{name}"
            );
            assert!(
                CliGit.update_ref_cas(&loc, name, &older, &tip).is_err(),
                "{name}"
            );
            assert!(
                CliGit
                    .update_ref_cas_with_sources(&loc, name, &older, &tip, &[])
                    .is_err(),
                "{name}"
            );
        }
        // An unqualified source is refused before the target is touched.
        assert!(
            CliGit
                .update_ref_cas_with_sources(
                    &loc,
                    "refs/heads/main",
                    &older,
                    &tip,
                    &[("HEAD".into(), tip.clone())],
                )
                .is_err()
        );
        assert_eq!(repo.out(&["rev-parse", "refs/heads/main"]), tip);
        assert_eq!(repo.out(&["rev-parse", "refs/heads/side"]), tip);
        assert!(!repo.dir.join(".git/ORIG_HEAD").exists());
    }

    /// Regression: fully qualified symbolic refs passed the namespace check and
    /// `update-ref` dereferenced them, so a CAS on `refs/heads/alias` advanced
    /// the protected ref it pointed at.
    #[test]
    fn cas_ref_updates_refuse_symbolic_targets_without_advancing_referent() {
        let repo = TestRepo::new("plumb-cas-symref-target");
        ident(&repo.dir);
        repo.commit_file("f.txt", "one\n", "c0");
        let old = repo.head();
        repo.commit_file("g.txt", "two\n", "c1");
        let new = repo.head();
        let loc = repo.loc();
        git_in(&repo.dir, &["update-ref", "refs/heads/victim", &old]);
        git_in(
            &repo.dir,
            &["symbolic-ref", "refs/heads/alias", "refs/heads/victim"],
        );

        assert!(
            CliGit
                .update_ref_cas_outcome(&loc, "refs/heads/alias", &new, &old)
                .is_err()
        );
        assert!(
            CliGit
                .update_ref_cas(&loc, "refs/heads/alias", &new, &old)
                .is_err()
        );
        assert!(
            CliGit
                .update_ref_cas_with_sources(&loc, "refs/heads/alias", &new, &old, &[])
                .is_err()
        );

        assert_eq!(repo.out(&["rev-parse", "refs/heads/victim"]), old);
        assert_eq!(
            repo.out(&["symbolic-ref", "refs/heads/alias"]),
            "refs/heads/victim"
        );
        assert_eq!(repo.out(&["rev-parse", "refs/heads/alias"]), old);
    }

    /// Regression: the fenced transaction's source `verify` followed a
    /// symbolic source, accepting a lane alias to another ref whose oid matched
    /// the captured tip instead of refusing the symbolic source itself.
    #[test]
    fn fenced_ref_update_refuses_symbolic_source() {
        let repo = TestRepo::new("plumb-cas-symref-source");
        ident(&repo.dir);
        repo.commit_file("base.txt", "base\n", "base");
        let base = repo.head();
        repo.commit_file("next.txt", "next\n", "next");
        let next = repo.head();
        git_in(&repo.dir, &["update-ref", "refs/heads/main", &base]);
        git_in(&repo.dir, &["update-ref", "refs/heads/victim", &base]);
        git_in(
            &repo.dir,
            &["symbolic-ref", "refs/heads/alias", "refs/heads/victim"],
        );
        let loc = repo.loc();

        let error = CliGit
            .update_ref_cas_with_sources(
                &loc,
                "refs/heads/main",
                &next,
                &base,
                &[("refs/heads/alias".into(), base.clone())],
            )
            .unwrap_err();
        assert!(
            error.to_string().contains("symbolic ref"),
            "unexpected error: {error}"
        );
        assert_eq!(repo.out(&["rev-parse", "refs/heads/main"]), base);
        assert_eq!(repo.out(&["rev-parse", "refs/heads/victim"]), base);
        assert_eq!(
            repo.out(&["symbolic-ref", "refs/heads/alias"]),
            "refs/heads/victim"
        );
    }

    #[test]
    fn commit_metadata_parser_is_all_or_error() {
        let repo = TestRepo::new("plumb-commit-parser");
        ident(&repo.dir);
        repo.commit_file("first.txt", "first\n", "first");
        let oid_a = repo.head();
        repo.commit_file("second.txt", "second\n", "second");
        let oid_b = repo.head();
        let date = repo.out(&["show", "-s", "--format=%aI", &oid_b]);
        let record = |oid: &str, parent: &str, name: &str, date: &str, message: &str| {
            let mut rec = [oid, parent, name, "author@example.test", date, message].join("\0");
            rec.push('\0');
            rec
        };
        let valid_a = record(&oid_a, "", "first", &date, "one\u{1f}\u{1e}");
        let valid_b = record(&oid_b, &oid_a, "second", &date, "two");
        let mut paired = valid_a.clone();
        paired.push_str(&valid_b);
        let parsed = parse_commit_metas(&paired).unwrap();
        assert_eq!(
            parsed,
            vec![
                CommitMeta {
                    oid: oid_a.clone(),
                    parent: String::new(),
                    parents: vec![],
                    message: "one\u{1f}\u{1e}\n".into(),
                    author: Author {
                        name: "first".into(),
                        email: "author@example.test".into(),
                        date: date.clone(),
                    },
                },
                CommitMeta {
                    oid: oid_b.clone(),
                    parent: oid_a.clone(),
                    parents: vec![oid_a.clone()],
                    message: "two\n".into(),
                    author: Author {
                        name: "second".into(),
                        email: "author@example.test".into(),
                        date: date.clone(),
                    },
                },
            ]
        );

        // Two records glued without the separator the parser splits on.
        let mut doubled = valid_a.clone();
        doubled.push_str(&valid_a);
        for malformed in [
            // A truncated final record has no NUL terminator.
            format!("{oid_a}\0\0name\0author@example.test\0{date}\0message"),
            // Wrong arity despite a terminator.
            format!("{oid_a}\0\0name\0author@example.test\0{date}\0"),
            record("bad-oid", "", "name", &date, "message"),
            record(&oid_a, "bad-parent", "name", &date, "message"),
            doubled,
            record(&oid_a, "", "name", "", "message"),
        ] {
            assert!(parse_commit_metas(&malformed).is_err(), "{malformed:?}");
        }
    }

    #[test]
    fn commit_metas_carry_every_parent() {
        let repo = TestRepo::new("plumb-commit-parents");
        ident(&repo.dir);
        let commit_file = |path: &str, content: &str, message: &str| {
            std::fs::write(repo.dir.join(path), content).unwrap();
            git_in(&repo.dir, &["add", path]);
            git_in(
                &repo.dir,
                &["-c", "commit.gpgsign=false", "commit", "-q", "-m", message],
            );
        };
        commit_file("first.txt", "first\n", "root");
        let root = repo.head();
        git_in(&repo.dir, &["checkout", "-q", "-b", "side"]);
        commit_file("side.txt", "side\n", "side");
        let side = repo.head();
        git_in(&repo.dir, &["checkout", "-q", "main"]);
        commit_file("main.txt", "main\n", "main");
        let first_parent = repo.head();
        git_in(
            &repo.dir,
            &[
                "-c",
                "commit.gpgsign=false",
                "merge",
                "--no-ff",
                "-q",
                "-m",
                "merge side",
                "side",
            ],
        );
        let merge_oid = repo.head();
        let commits = CliGit.commits(&repo.loc(), &root, &merge_oid).unwrap();
        let merge = commits
            .iter()
            .find(|commit| commit.oid == merge_oid)
            .expect("range includes merge commit");
        assert_eq!(merge.parents, [first_parent.clone(), side]);
        assert_eq!(merge.parent, first_parent);
    }

    #[test]
    fn merge_base_protocol_distinguishes_unrelated_from_corrupt_output() {
        assert!(parse_merge_base(0, "garbage\n", "").is_err());
        assert_eq!(parse_merge_base(1, "", "").unwrap(), None);
    }

    #[test]
    fn merge_tree_clean_folds_disjoint_branches() {
        let repo = TestRepo::new("plumb-clean");
        ident(&repo.dir);
        repo.commit_file("base.txt", "base\n", "c0");
        let loc = repo.loc();
        let base = repo.head();

        // Two diverged branches touching disjoint files.
        git_in(&repo.dir, &["checkout", "-q", "-b", "feat"]);
        repo.commit_file("feat.txt", "feat\n", "feat add");
        let feat = repo.head();
        git_in(&repo.dir, &["checkout", "-q", "main"]);
        repo.commit_file("main.txt", "main\n", "main add");
        let main = repo.head();

        let outcome = CliGit.merge_tree(&loc, &main, &feat).unwrap();
        let tree = match outcome {
            MergeTreeOutcome::Clean { tree } => tree,
            other => panic!("expected clean, got {other:?}"),
        };

        // The folded commit carries both parents and the union of both trees,
        // without ever checking anything out.
        let merge = CliGit
            .commit_tree(&loc, &tree, &[&main, &feat], "fold feat")
            .unwrap();
        let parents = repo.out(&["rev-list", "--parents", "-n", "1", &merge]);
        assert!(
            parents.contains(&main) && parents.contains(&feat),
            "{parents}"
        );
        let files = repo.out(&["ls-tree", "-r", "--name-only", &merge]);
        assert!(
            files.contains("feat.txt") && files.contains("main.txt"),
            "{files}"
        );
        // Worktree/HEAD untouched by the object-DB fold.
        assert_eq!(repo.head(), main);
        assert_ne!(base, main);
    }

    #[test]
    fn merge_tree_reports_conflicted_paths() {
        let repo = TestRepo::new("plumb-conflict");
        ident(&repo.dir);
        repo.commit_file("f.txt", "base\n", "c0");
        let loc = repo.loc();

        git_in(&repo.dir, &["checkout", "-q", "-b", "feat"]);
        repo.commit_file("f.txt", "feat\n", "feat edit");
        let feat = repo.head();
        git_in(&repo.dir, &["checkout", "-q", "main"]);
        repo.commit_file("f.txt", "main\n", "main edit");
        let main = repo.head();

        match CliGit.merge_tree(&loc, &main, &feat).unwrap() {
            MergeTreeOutcome::Conflict { paths, .. } => {
                assert_eq!(paths, vec!["f.txt".to_string()]);
            }
            other => panic!("expected conflict, got {other:?}"),
        }
    }

    #[test]
    fn update_ref_cas_advances_then_refuses_stale() {
        let repo = TestRepo::new("plumb-cas");
        ident(&repo.dir);
        repo.commit_file("f.txt", "one\n", "c0");
        let loc = repo.loc();
        let main0 = repo.head();
        repo.commit_file("g.txt", "two\n", "c1");
        let main1 = repo.head();

        // Fresh old → advances (rewind main to main0).
        assert!(
            CliGit
                .update_ref_cas(&loc, "refs/heads/main", &main0, &main1)
                .unwrap()
        );
        assert_eq!(repo.out(&["rev-parse", "refs/heads/main"]), main0);

        // Stale old (ref already moved) → Ok(false), ref untouched.
        assert!(
            !CliGit
                .update_ref_cas(&loc, "refs/heads/main", &main1, &main1)
                .unwrap()
        );
        assert_eq!(repo.out(&["rev-parse", "refs/heads/main"]), main0);
    }

    #[test]
    fn classify_cas_failure_is_typed_and_fails_closed() {
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        // Moved only when the ref is provably elsewhere, regardless of stderr text.
        assert_eq!(
            classify_cas_failure(&RefRead::At(b.clone()), &a, "localized garbage"),
            CasOutcome::Moved { actual: b.clone() }
        );
        assert_eq!(
            classify_cas_failure(&RefRead::Missing, &a, ""),
            CasOutcome::Missing
        );
        // Still at old, unreadable, or garbled reread: Other (fail closed), even
        // if stderr happens to contain the old magic phrase.
        for r in [
            RefRead::At(a.clone()),
            RefRead::At("garbled".into()),
            RefRead::Unknown,
        ] {
            assert!(matches!(
                classify_cas_failure(&r, &a, "but expected"),
                CasOutcome::Other(_)
            ));
        }
    }

    #[test]
    fn update_ref_cas_missing_ref_is_error_not_moved() {
        let repo = TestRepo::new("plumb-cas-missing");
        ident(&repo.dir);
        repo.commit_file("f.txt", "one\n", "c0");
        let loc = repo.loc();
        let main0 = repo.head();
        let out = CliGit
            .update_ref_cas_outcome(&loc, "refs/heads/nope", &main0, &main0)
            .unwrap();
        assert_eq!(out, CasOutcome::Missing);
        assert!(
            CliGit
                .update_ref_cas(&loc, "refs/heads/nope", &main0, &main0)
                .is_err()
        );
    }

    #[test]
    fn update_ref_cas_stale_is_moved_with_actual() {
        let repo = TestRepo::new("plumb-cas-moved");
        ident(&repo.dir);
        repo.commit_file("f.txt", "one\n", "c0");
        let loc = repo.loc();
        let main0 = repo.head();
        repo.commit_file("g.txt", "two\n", "c1");
        let main1 = repo.head();
        let out = CliGit
            .update_ref_cas_outcome(&loc, "refs/heads/main", &main0, &main0)
            .unwrap();
        assert_eq!(out, CasOutcome::Moved { actual: main1 });
    }

    #[test]
    fn fenced_update_ref_aborts_when_source_moves_and_keeps_target() {
        let repo = TestRepo::new("plumb-source-fence");
        ident(&repo.dir);
        repo.commit_file("base", "base\n", "base");
        let loc = repo.loc();
        let target_before = repo.head();
        git_in(&repo.dir, &["branch", "source"]);
        git_in(&repo.dir, &["checkout", "-q", "source"]);
        repo.commit_file("source", "one\n", "source one");
        let captured_source = repo.head();
        repo.commit_file("source", "two\n", "source two");
        let moved_source = repo.head();
        git_in(&repo.dir, &["checkout", "-q", "main"]);
        repo.commit_file("target", "next\n", "target next");
        let target_new = repo.head();
        git_in(
            &repo.dir,
            &["update-ref", "refs/heads/main", &target_before],
        );

        let outcome = CliGit
            .update_ref_cas_with_sources(
                &loc,
                "refs/heads/main",
                &target_new,
                &target_before,
                &[("refs/heads/source".into(), captured_source)],
            )
            .unwrap();
        assert_eq!(
            outcome,
            CasOutcome::SourceMoved {
                name: "refs/heads/source".into(),
                actual: moved_source,
            }
        );
        assert_eq!(repo.out(&["rev-parse", "refs/heads/main"]), target_before);
    }

    #[test]
    fn fenced_update_ref_with_target_already_at_new_fails_closed_not_moved() {
        // A read timeout can kill `update-ref --stdin` after it committed; the
        // re-read then finds the target at our own `new`. That must not read
        // as a lost race (`Moved`), which would re-fold over a landed update.
        let repo = TestRepo::new("plumb-fence-landed");
        ident(&repo.dir);
        repo.commit_file("base", "base\n", "base");
        let loc = repo.loc();
        let target_old = repo.head();
        git_in(&repo.dir, &["branch", "source"]);
        let source = repo.out(&["rev-parse", "refs/heads/source"]);
        repo.commit_file("target", "next\n", "target next");
        let target_new = repo.head();
        git_in(&repo.dir, &["branch", "candidate", &target_new]);
        // main is already at `new`, so the `update new old` verify fails just
        // like the post-commit re-read of a timed-out transaction would see.
        assert_eq!(repo.out(&["rev-parse", "refs/heads/main"]), target_new);

        let outcome = CliGit
            .update_ref_cas_with_sources(
                &loc,
                "refs/heads/main",
                "refs/heads/candidate",
                &target_old,
                &[("refs/heads/source".into(), source)],
            )
            .unwrap();
        assert!(
            matches!(outcome, CasOutcome::Other(_)),
            "target at new must be ambiguous, got {outcome:?}"
        );
        assert_eq!(repo.out(&["rev-parse", "refs/heads/main"]), target_new);
    }

    #[test]
    fn merge_tree_refuses_a_non_utf8_conflicted_path() {
        let repo = TestRepo::new("plumb-conflict-non-utf8");
        ident(&repo.dir);
        let loc = repo.loc();

        fn git_with_input(repo: &TestRepo, args: &[&str], input: &[u8]) -> Vec<u8> {
            use std::io::Write as _;

            let mut child = thegn_core::util::git_cmd(&repo.dir)
                .args(args)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(input).unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr)
            );
            output.stdout
        }

        let blob = |contents: &[u8]| {
            String::from_utf8(git_with_input(
                &repo,
                &["hash-object", "-w", "--stdin"],
                contents,
            ))
            .unwrap()
            .trim()
            .to_string()
        };
        let tree = |blob: &str| {
            let mut input = format!("100644 blob {blob}\t").into_bytes();
            input.extend_from_slice(b"bad\xffname.txt\0");
            String::from_utf8(git_with_input(&repo, &["mktree", "-z"], &input))
                .unwrap()
                .trim()
                .to_string()
        };
        let commit = |tree: &str, parent: Option<&str>, message: &str| {
            let mut args = vec!["commit-tree", tree];
            if let Some(parent) = parent {
                args.extend(["-p", parent]);
            }
            args.extend(["-m", message]);
            repo.out(&args)
        };

        let base = commit(&tree(&blob(b"base\n")), None, "base");
        let feat = commit(&tree(&blob(b"feat\n")), Some(&base), "feat edit");
        let main = commit(&tree(&blob(b"main\n")), Some(&base), "main edit");

        match CliGit.merge_tree(&loc, &main, &feat) {
            Err(e) => assert!(format!("{e:#}").contains("not valid UTF-8"), "{e:#}"),
            Ok(other) => panic!("non-UTF-8 conflict path must not decode lossily: {other:?}"),
        }
    }

    #[test]
    fn commits_refuses_a_non_utf8_author_name() {
        use std::io::Write as _;
        let repo = TestRepo::new("plumb-commits-non-utf8");
        ident(&repo.dir);
        repo.commit_file("base.txt", "base\n", "base");
        let base = repo.head();
        let tree = repo.out(&["rev-parse", "HEAD^{tree}"]);
        // `git commit` re-encodes a Latin-1 author into UTF-8, so write the
        // raw object: an author header holding a lone 0xE9 byte.
        let mut object = format!("tree {tree}\nparent {base}\nauthor Jos").into_bytes();
        object.extend_from_slice(b"\xe9 Author <author@example.test> 1700000000 +0000\n");
        object
            .extend_from_slice(b"committer C <c@example.test> 1700000000 +0000\n\nlatin1 author\n");
        let mut child = thegn_core::util::git_cmd(&repo.dir)
            .args(["hash-object", "-t", "commit", "-w", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&object).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        let tip = String::from_utf8(output.stdout).unwrap().trim().to_string();

        match CliGit.commits(&repo.loc(), &base, &tip) {
            Err(e) => assert!(format!("{e:#}").contains("not valid UTF-8"), "{e:#}"),
            Ok(commits) => panic!("non-UTF-8 author must not decode lossily: {commits:?}"),
        }
    }

    #[test]
    fn snapshot_worktree_commits_dirty_and_noops_clean() {
        let repo = TestRepo::new("plumb-snap");
        ident(&repo.dir);
        repo.commit_file("f.txt", "one\n", "c0");
        let loc = repo.loc();

        // Clean → None.
        assert!(
            CliGit
                .snapshot_worktree(&loc, "snap", false)
                .unwrap()
                .is_none()
        );

        // Dirty (tracked edit + new file) → a real commit folding both.
        std::fs::write(repo.dir.join("f.txt"), "edited\n").unwrap();
        std::fs::write(repo.dir.join("new.txt"), "n\n").unwrap();
        let tip = CliGit
            .snapshot_worktree(&loc, "snap dirty", false)
            .unwrap()
            .expect("dirty snapshot");
        assert_eq!(tip, repo.head());
        assert!(!CliGit.is_dirty(&loc).unwrap());
        let files = repo.out(&["ls-tree", "-r", "--name-only", "HEAD"]);
        assert!(files.contains("new.txt"), "{files}");
    }

    /// Regression: a snapshot commit under an ambient `commit.gpgSign = true` must
    /// not stall on a signer. With `[git] override_gpg = true` the snapshot skips
    /// signing entirely (`-c commit.gpgSign=false`) and completes unsigned; the
    /// deliberately-failing signer (`gpg.program = false`, which exits fast rather
    /// than prompting so the test can never hang) proves the signing path is not
    /// taken. Without the override the same setup fails — the exact hazard the fix
    /// prevents (a real gpg-agent would block on a pinentry instead of failing).
    #[test]
    fn snapshot_worktree_override_gpg_skips_signing_and_cannot_hang() {
        let repo = TestRepo::new("plumb-snap-gpg");
        git_in(&repo.dir, &["config", "user.name", "t"]);
        git_in(&repo.dir, &["config", "user.email", "t@e"]);
        git_in(&repo.dir, &["config", "commit.gpgsign", "false"]);
        let loc = repo.loc();
        repo.commit_file("f.txt", "one\n", "c0"); // base, unsigned

        // Turn on ambient signing, but point the signer at a program that fails
        // immediately — a stand-in for the pinentry that would hang a headless op.
        git_in(&repo.dir, &["config", "commit.gpgsign", "true"]);
        git_in(&repo.dir, &["config", "gpg.program", "false"]);

        // override_gpg = true ⇒ signing disabled ⇒ the commit succeeds, unsigned.
        std::fs::write(repo.dir.join("f.txt"), "edited\n").unwrap();
        let tip = CliGit
            .snapshot_worktree(&loc, "snap gpg", true)
            .unwrap()
            .expect("dirty snapshot");
        assert_eq!(tip, repo.head());
        let raw = repo.out(&["cat-file", "-p", "HEAD"]);
        assert!(
            !raw.contains("gpgsig"),
            "override_gpg must produce an unsigned snapshot: {raw}"
        );

        // Without the override, the ambient gpgsign makes the very same snapshot
        // fail (a real agent would hang instead) — this is what the fix guards.
        std::fs::write(repo.dir.join("f.txt"), "edited-again\n").unwrap();
        let before_failed_snapshot = repo.head();
        assert!(
            CliGit.snapshot_worktree(&loc, "snap gpg 2", false).is_err(),
            "without override_gpg, an ambient commit.gpgSign snapshots must not succeed silently"
        );
        assert_eq!(
            repo.head(),
            before_failed_snapshot,
            "a failed ambient signature must not advance the branch"
        );
    }

    #[test]
    fn snapshot_commit_failure_restores_the_partially_staged_index() {
        let repo = TestRepo::new("plumb-snap-restore-index");
        ident(&repo.dir);
        git_in(&repo.dir, &["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.dir.join("f.txt"), "before f\n").unwrap();
        git_in(&repo.dir, &["add", "f.txt"]);
        git_in(
            &repo.dir,
            &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "f seed"],
        );
        std::fs::write(repo.dir.join("g.txt"), "before g\n").unwrap();
        git_in(&repo.dir, &["add", "g.txt"]);
        git_in(
            &repo.dir,
            &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "g seed"],
        );
        let loc = repo.loc();

        std::fs::write(repo.dir.join("f.txt"), "staged f\n").unwrap();
        git_in(&repo.dir, &["add", "f.txt"]);
        std::fs::write(repo.dir.join("g.txt"), "unstaged g\n").unwrap();
        git_in(&repo.dir, &["config", "commit.gpgsign", "true"]);
        git_in(&repo.dir, &["config", "gpg.program", "false"]);
        let head_before = repo.head();

        assert!(
            CliGit
                .snapshot_worktree(&loc, "snap failure", false)
                .is_err()
        );

        assert_eq!(repo.head(), head_before);
        assert_eq!(repo.out(&["status", "--porcelain"]), "M  f.txt\n M g.txt");
    }

    #[test]
    fn snapshot_commit_failure_preserves_intent_to_add_entries() {
        let repo = TestRepo::new("plumb-snap-restore-ita");
        ident(&repo.dir);
        git_in(&repo.dir, &["config", "commit.gpgsign", "false"]);
        repo.commit_file("f.txt", "seed\n", "seed");
        let loc = repo.loc();

        std::fs::write(repo.dir.join("new.txt"), "new line\n").unwrap();
        git_in(&repo.dir, &["add", "-N", "new.txt"]);
        git_in(&repo.dir, &["config", "commit.gpgsign", "true"]);
        git_in(&repo.dir, &["config", "gpg.program", "false"]);
        let head_before = repo.head();
        let index_before = repo.out(&["ls-files", "--stage"]);
        assert!(index_before.contains("new.txt"), "{index_before}");
        // `out` trims, which would drop the empty index column.
        let status = || String::from_utf8(repo.out_bytes(&["status", "--porcelain"])).unwrap();
        assert_eq!(status(), " A new.txt\n");

        assert!(
            CliGit
                .snapshot_worktree(&loc, "snap ita failure", false)
                .is_err()
        );

        assert_eq!(repo.head(), head_before);
        assert_eq!(repo.out(&["ls-files", "--stage"]), index_before);
        assert_eq!(status(), " A new.txt\n");
    }

    #[test]
    fn snapshot_add_failure_restores_index_and_reports_add() {
        let repo = TestRepo::new("plumb-snap-add-fail");
        ident(&repo.dir);
        repo.commit_file("f.txt", "before\n", "base");
        std::fs::write(repo.dir.join("f.txt"), "staged\n").unwrap();
        git_in(&repo.dir, &["add", "f.txt"]);
        let before = repo.out(&["ls-files", "-s"]);
        let head = repo.out(&["rev-parse", "HEAD"]);
        // An embedded repository with no commit makes `git add -A` fail
        // ("does not have a commit checked out") after write-tree succeeded.
        let sub = repo.dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        git_in(&sub, &["init", "-q"]);
        std::fs::write(sub.join("a.txt"), "x\n").unwrap();

        let error = CliGit
            .snapshot_worktree(&repo.loc(), "snap add failure", false)
            .unwrap_err();
        let detail = format!("{error:#}");
        assert!(detail.contains("add -A"), "{detail}");
        assert!(!detail.contains("also failed"), "{detail}");
        assert_eq!(repo.out(&["ls-files", "-s"]), before);
        assert_eq!(repo.out(&["rev-parse", "HEAD"]), head);
    }

    /// Regression: with a merge whose conflicts are resolved but not yet
    /// committed, `write-tree` succeeds, so the snapshot `git commit` used to
    /// conclude the user's merge (a two-parent commit, MERGE_HEAD consumed).
    #[test]
    fn snapshot_refuses_while_a_merge_is_in_progress() {
        let repo = TestRepo::new("plumb-snap-mid-merge");
        ident(&repo.dir);
        repo.commit_file("f.txt", "base\n", "base");
        git_in(&repo.dir, &["checkout", "-q", "-b", "side"]);
        repo.commit_file("f.txt", "side\n", "side");
        git_in(&repo.dir, &["checkout", "-q", "main"]);
        repo.commit_file("f.txt", "main\n", "main");
        let head_before = repo.head();
        let merge = thegn_core::util::git_cmd(&repo.dir)
            .args(["-c", "commit.gpgsign=false", "merge", "-q", "side"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap();
        assert!(!merge.status.success(), "the merge must stop on a conflict");
        std::fs::write(repo.dir.join("f.txt"), "resolved\n").unwrap();
        git_in(&repo.dir, &["add", "f.txt"]);
        assert!(repo.out(&["ls-files", "-u"]).is_empty());

        let error = CliGit
            .snapshot_worktree(&repo.loc(), "snap mid-merge", false)
            .unwrap_err();
        assert!(format!("{error:#}").contains("MERGE_HEAD"), "{error:#}");
        assert_eq!(repo.head(), head_before);
        assert_eq!(
            repo.out(&["rev-parse", "--verify", "--quiet", "MERGE_HEAD"]),
            repo.out(&["rev-parse", "side"])
        );
        assert_eq!(repo.out(&["status", "--porcelain"]), "M  f.txt");
    }

    #[test]
    fn snapshot_ignores_same_named_refs_in_another_worktree() {
        let repo = TestRepo::new("plumb-snap-pseudoref-name-ref");
        ident(&repo.dir);
        repo.commit_file("f.txt", "base\n", "base");
        let linked = repo.dir.join("linked");
        git_in(
            &repo.dir,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "linked",
                linked.to_str().unwrap(),
            ],
        );
        for name in super::SEQUENCER_PSEUDO_REFS {
            git_in(
                &repo.dir,
                &["update-ref", &format!("refs/heads/{name}"), &repo.head()],
            );
        }
        std::fs::write(linked.join("f.txt"), "dirty\n").unwrap();

        let tip = CliGit
            .snapshot_worktree(
                &GitLoc::Local(linked.clone()),
                "snapshot with colliding refs",
                false,
            )
            .unwrap()
            .expect("dirty linked worktree should be snapshotted");
        assert_eq!(
            tip,
            CliGit.rev_parse(&GitLoc::Local(linked), "HEAD").unwrap()
        );
        assert_eq!(
            repo.out(&["rev-parse", "refs/heads/MERGE_HEAD"]),
            repo.head()
        );
    }

    #[test]
    fn snapshot_refuses_clean_worktree_with_no_commit_merge_in_progress() {
        let repo = TestRepo::new("plumb-snap-clean-merge");
        ident(&repo.dir);
        repo.commit_file("base.txt", "base\n", "base");
        git_in(&repo.dir, &["checkout", "-q", "-b", "side"]);
        repo.commit_file("side.txt", "side\n", "side");
        let side = repo.head();
        git_in(&repo.dir, &["checkout", "-q", "main"]);
        let head_before = repo.head();
        git_in(
            &repo.dir,
            &[
                "-c",
                "commit.gpgsign=false",
                "merge",
                "--no-commit",
                "-s",
                "ours",
                "side",
            ],
        );
        assert!(repo.out(&["status", "--porcelain"]).is_empty());
        assert_eq!(repo.out(&["rev-parse", "MERGE_HEAD"]), side);

        let error = CliGit
            .snapshot_worktree(&repo.loc(), "must refuse clean operation", false)
            .unwrap_err();
        assert!(format!("{error:#}").contains("MERGE_HEAD"), "{error:#}");
        assert_eq!(repo.head(), head_before);
        assert_eq!(repo.out(&["rev-parse", "MERGE_HEAD"]), side);
        assert!(repo.out(&["status", "--porcelain"]).is_empty());
    }

    #[test]
    fn snapshot_refuses_resolved_cherry_pick_conflict() {
        let repo = TestRepo::new("plumb-snap-cherry-conflict");
        ident(&repo.dir);
        repo.commit_file("f.txt", "base\n", "base");
        let base = repo.head();
        git_in(&repo.dir, &["checkout", "-q", "-b", "pick"]);
        repo.commit_file("f.txt", "picked\n", "picked");
        let picked = repo.head();
        git_in(&repo.dir, &["checkout", "-q", "main"]);
        repo.commit_file("f.txt", "main\n", "main");
        let head_before = repo.head();
        let cherry = thegn_core::util::git_cmd(&repo.dir)
            .args(["cherry-pick", &picked])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap();
        assert!(!cherry.status.success(), "the cherry-pick must conflict");
        std::fs::write(repo.dir.join("f.txt"), "resolved cherry\n").unwrap();
        git_in(&repo.dir, &["add", "f.txt"]);
        let error = CliGit
            .snapshot_worktree(&repo.loc(), "snap mid-cherry-pick", false)
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("CHERRY_PICK_HEAD"),
            "{error:#}"
        );
        assert_eq!(repo.head(), head_before);
        assert_eq!(repo.out(&["rev-parse", "CHERRY_PICK_HEAD"]), picked);
        assert_eq!(repo.out(&["status", "--porcelain"]), "M  f.txt");
        assert_eq!(repo.out(&["rev-parse", "HEAD~1"]), base);
    }

    #[test]
    fn snapshot_refuses_resolved_revert_conflict() {
        let repo = TestRepo::new("plumb-snap-revert-conflict");
        ident(&repo.dir);
        repo.commit_file("f.txt", "base\n", "base");
        repo.commit_file("f.txt", "target\n", "target");
        let target = repo.head();
        repo.commit_file("f.txt", "later\n", "later");
        let head_before = repo.head();
        let revert = thegn_core::util::git_cmd(&repo.dir)
            .args(["revert", &target])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap();
        assert!(!revert.status.success(), "the revert must conflict");
        std::fs::write(repo.dir.join("f.txt"), "resolved revert\n").unwrap();
        git_in(&repo.dir, &["add", "f.txt"]);
        let error = CliGit
            .snapshot_worktree(&repo.loc(), "snap mid-revert", false)
            .unwrap_err();
        assert!(format!("{error:#}").contains("REVERT_HEAD"), "{error:#}");
        assert_eq!(repo.head(), head_before);
        assert_eq!(repo.out(&["rev-parse", "REVERT_HEAD"]), target);
        assert_eq!(repo.out(&["status", "--porcelain"]), "M  f.txt");
    }

    #[test]
    fn snapshot_refuses_before_add_when_the_index_cannot_be_captured() {
        let repo = TestRepo::new("plumb-snap-unmerged-index");
        ident(&repo.dir);
        std::fs::write(repo.dir.join("f.txt"), "base f\n").unwrap();
        git_in(&repo.dir, &["add", "f.txt"]);
        git_in(
            &repo.dir,
            &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "base"],
        );
        std::fs::write(repo.dir.join("g.txt"), "base g\n").unwrap();
        git_in(&repo.dir, &["add", "g.txt"]);
        git_in(
            &repo.dir,
            &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "g seed"],
        );
        let base = repo.head();
        git_in(&repo.dir, &["checkout", "-q", "-b", "side"]);
        std::fs::write(repo.dir.join("f.txt"), "side f\n").unwrap();
        git_in(&repo.dir, &["add", "f.txt"]);
        git_in(
            &repo.dir,
            &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "side"],
        );
        let theirs = repo.head();
        git_in(&repo.dir, &["checkout", "-q", "main"]);
        std::fs::write(repo.dir.join("f.txt"), "main f\n").unwrap();
        git_in(&repo.dir, &["add", "f.txt"]);
        git_in(
            &repo.dir,
            &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "main"],
        );
        let ours = repo.head();
        git_in(&repo.dir, &["read-tree", "-m", &base, &ours, &theirs]);
        assert!(!repo.out(&["ls-files", "-u"]).is_empty());
        std::fs::write(repo.dir.join("g.txt"), "unstaged g\n").unwrap();
        let loc = repo.loc();

        assert!(
            CliGit
                .snapshot_worktree(&loc, "must refuse", false)
                .is_err()
        );

        let status = repo.out(&["status", "--porcelain"]);
        assert!(status.lines().any(|line| line == " M g.txt"), "{status}");
        assert!(!status.lines().any(|line| line == "M  g.txt"), "{status}");
    }

    // --- truncation / mutation / shape tables (THE-383) ---

    /// Message holding tab, newline, a non-ASCII char and an embedded `\r`.
    const HOSTILE_MESSAGE: &str = "tab\there\nnew line \u{e9}\rcr";
    const META_DATE: &str = "2026-01-02T03:04:05+00:00";

    fn meta_oid(n: usize) -> String {
        format!("{n:040x}")
    }

    fn meta_fields(n: usize) -> Vec<String> {
        let parent = if n == 0 {
            String::new()
        } else {
            meta_oid(n - 1)
        };
        vec![
            meta_oid(n),
            parent,
            "Ann \u{d6}".to_string(),
            "a@e".to_string(),
            META_DATE.to_string(),
            HOSTILE_MESSAGE.to_string(),
        ]
    }

    fn meta_record(fields: &[String]) -> String {
        let mut out = fields.join("\0");
        out.push('\0');
        out
    }

    fn meta_records(count: usize) -> Vec<String> {
        let mut records = Vec::new();
        for n in 0..count {
            records.push(meta_record(&meta_fields(n)));
        }
        records
    }

    fn meta_with(index: usize, value: &str) -> String {
        let mut fields = meta_fields(1);
        fields[index] = value.to_string();
        meta_record(&fields)
    }

    #[test]
    fn commit_metas_truncation_table_every_byte_offset() {
        let records = meta_records(4);
        let input: String = records.concat();
        let mut bounds = vec![0usize];
        let mut total = 0usize;
        for record in &records {
            total += record.len();
            bounds.push(total);
        }
        for cut in 0..=input.len() {
            if !input.is_char_boundary(cut) {
                continue;
            }
            let parsed = parse_commit_metas(&input[..cut]);
            match bounds.iter().position(|b| *b == cut) {
                Some(count) => {
                    let rows = parsed.unwrap_or_else(|e| panic!("cut {cut} must parse: {e}"));
                    assert_eq!(rows.len(), count, "cut {cut}");
                }
                None => assert!(parsed.is_err(), "cut {cut} mid-record must be rejected"),
            }
        }
    }

    #[test]
    fn commit_metas_hostile_message_round_trips() {
        let parsed = parse_commit_metas(&meta_records(2).concat()).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[1].message, format!("{HOSTILE_MESSAGE}\n"));
        assert_eq!(parsed[1].author.name, "Ann \u{d6}");
        assert_eq!(parsed[1].parents, vec![meta_oid(0)]);
        assert_eq!(parsed[0].parent, "");
    }

    #[test]
    fn commit_metas_mutation_table() {
        let good = meta_with(2, "Ann");
        let mut missing = meta_fields(1);
        missing.remove(3);
        let mut seven = meta_fields(1);
        seven.push("extra".to_string());
        let arity = "expected a multiple of 6";
        let table = vec![
            (
                "non-hex oid",
                meta_with(0, &"z".repeat(40)),
                "invalid commit object id",
            ),
            (
                "39-char oid",
                meta_with(0, &"a".repeat(39)),
                "invalid commit object id",
            ),
            ("empty oid", meta_with(0, ""), "invalid commit object id"),
            (
                "non-hex parent",
                meta_with(1, &"z".repeat(40)),
                "invalid parent object ids",
            ),
            (
                "short parent",
                meta_with(1, "abc"),
                "invalid parent object ids",
            ),
            ("empty date", meta_with(4, ""), "invalid author date"),
            (
                "spaced date",
                meta_with(4, "2026-01-02 03:04"),
                "invalid author date",
            ),
            ("tab date", meta_with(4, "\t"), "invalid author date"),
            (
                "duplicate record",
                format!("{good}{good}"),
                "duplicate commit object id",
            ),
            ("extra trailing NUL", format!("{good}\0"), arity),
            ("doubled NUL", good.replacen('\0', "\0\0", 1), arity),
            ("missing field", meta_record(&missing), arity),
            ("extra field", meta_record(&seven), arity),
            (
                "no final NUL",
                good.trim_end_matches('\0').to_string(),
                "final NUL",
            ),
        ];
        for (label, input, expect) in &table {
            let error = parse_commit_metas(input).expect_err(label);
            assert!(error.to_string().contains(expect), "{label}: {error}");
        }
    }

    #[test]
    fn commit_metas_date_is_opaque_so_letters_and_signs_are_accepted() {
        // The caller's format is `%aI` (strict ISO 8601), not a numeric
        // `%at`/`%ct`, so the date stays opaque: only empty /
        // whitespace-bearing dates are refused.
        for date in ["abc", "+100", "-5", "@100"] {
            let parsed = parse_commit_metas(&meta_with(4, date)).unwrap();
            assert_eq!(parsed[0].author.date, date);
        }
    }

    #[test]
    fn commit_metas_minimal_thousand_and_five_thousand() {
        assert_eq!(
            parse_commit_metas(&meta_records(1).concat()).unwrap().len(),
            1
        );
        assert_eq!(
            parse_commit_metas(&meta_records(1000).concat())
                .unwrap()
                .len(),
            1000
        );
        let parsed = parse_commit_metas(&meta_records(5000).concat()).unwrap();
        assert_eq!(parsed.len(), 5000);
        assert_eq!(parsed[4999].parent, meta_oid(4998));
    }

    #[test]
    fn merge_base_output_truncation_and_mutation_table() {
        let oid = "ab".repeat(20);
        let input = format!("{oid}\n");
        for cut in 0..=input.len() {
            let parsed = parse_merge_base(0, &input[..cut], "");
            if cut >= 40 {
                assert_eq!(parsed.unwrap(), Some(oid.clone()), "cut {cut}");
            } else {
                assert!(parsed.is_err(), "cut {cut} must be rejected");
            }
        }
        let bad = [
            ("empty", String::new()),
            ("blank line", "\n".to_string()),
            ("doubled newline", format!("{oid}\n\n")),
            ("crlf", format!("{oid}\r\n")),
            ("trailing space", format!("{oid} \n")),
            ("trailing NUL", format!("{oid}\0")),
            ("non-hex", format!("{}\n", "z".repeat(40))),
            ("two lines", format!("{oid}\n{oid}\n")),
            ("short", format!("{}\n", "a".repeat(39))),
            ("long", format!("{}\n", "a".repeat(41))),
        ];
        for (label, stdout) in &bad {
            assert!(parse_merge_base(0, stdout, "").is_err(), "{label}");
        }
        assert!(parse_merge_base(0, &"c".repeat(64), "").is_ok());
        let failed = parse_merge_base(2, "", " boom \n").unwrap_err();
        assert!(failed.to_string().contains("failed: boom"), "{failed}");
        assert_eq!(parse_merge_base(1, "ignored", "").unwrap(), None);
    }

    fn merge_tree_conflict_stdout(tree: &str) -> String {
        format!("{tree}\0a b.txt\0dir/\u{e9}.txt\0\0Auto-merging x\0CONFLICT (content): msg\0")
    }

    #[test]
    fn merge_tree_truncation_table_every_byte_offset() {
        let tree = "cd".repeat(20);
        let clean = format!("{tree}\n");
        for cut in 0..=clean.len() {
            let parsed = parse_merge_tree(0, &clean[..cut], "");
            if cut >= 40 {
                assert_eq!(
                    parsed.unwrap(),
                    MergeTreeOutcome::Clean { tree: tree.clone() },
                    "clean cut {cut}"
                );
            } else {
                assert!(parsed.is_err(), "clean cut {cut} must be rejected");
            }
        }

        let stdout = merge_tree_conflict_stdout(&tree);
        let full = MergeTreeOutcome::Conflict {
            tree: tree.clone(),
            paths: vec!["a b.txt".to_string(), "dir/\u{e9}.txt".to_string()],
        };
        // The path list ends at the empty separator record.
        let separator_end = stdout.find("\0\0").unwrap() + 2;
        for cut in 0..=stdout.len() {
            if !stdout.is_char_boundary(cut) {
                continue;
            }
            let prefix = &stdout[..cut];
            let parsed = parse_merge_tree(1, prefix, "");
            // Strict: a cut anywhere before the separator, or mid-record in
            // the informational messages, is rejected. Only a prefix that
            // ends on a record boundary after the separator parses, and then
            // always with the complete conflict list.
            if cut >= separator_end && prefix.ends_with('\0') {
                assert_eq!(
                    parsed.unwrap_or_else(|e| panic!("conflict cut {cut} must parse: {e}")),
                    full,
                    "cut {cut}"
                );
            } else {
                let Err(error) = parsed else {
                    panic!("conflict cut {cut} must be rejected");
                };
                if cut >= 41 {
                    assert!(
                        error.to_string().contains("truncated conflict output"),
                        "cut {cut}: {error}"
                    );
                }
            }
        }
        let whole = parse_merge_tree(1, &stdout, "").unwrap();
        assert_eq!(
            whole,
            MergeTreeOutcome::Conflict {
                tree,
                paths: vec!["a b.txt".to_string(), "dir/\u{e9}.txt".to_string()],
            }
        );
    }

    #[test]
    fn merge_tree_mutation_table() {
        let tree = "ef".repeat(20);
        let bad_oids = [
            ("empty", String::new()),
            ("non-hex", "z".repeat(40)),
            ("39-char", "a".repeat(39)),
            ("41-char", "a".repeat(41)),
            ("two oids", format!("{tree}\n{tree}")),
        ];
        for (label, oid) in &bad_oids {
            let clean = parse_merge_tree(0, &format!("{oid}\n"), "").unwrap_err();
            assert!(
                clean.to_string().contains("invalid tree oid"),
                "{label}: {clean}"
            );
            let conflict = parse_merge_tree(1, &format!("{oid}\0f\0"), "").unwrap_err();
            assert!(
                conflict.to_string().contains("on conflict"),
                "{label}: {conflict}"
            );
        }
        for code in [2, 128, -1] {
            let failed = parse_merge_tree(code, &tree, "boom\n").unwrap_err();
            assert!(
                failed.to_string().contains("failed: boom"),
                "{code}: {failed}"
            );
        }
    }

    #[test]
    fn merge_tree_tolerant_shapes_are_pinned() {
        let tree = "12".repeat(20);
        // Surrounding whitespace on the oid and trailing NULs are ignored.
        assert_eq!(
            parse_merge_tree(0, &format!("  {tree}\n\0\0junk"), "").unwrap(),
            MergeTreeOutcome::Clean { tree: tree.clone() }
        );
        // A doubled NUL right after the oid ends the path list immediately.
        assert_eq!(
            parse_merge_tree(1, &format!("{tree}\0\0f\0"), "").unwrap(),
            MergeTreeOutcome::Conflict {
                tree: tree.clone(),
                paths: vec![]
            }
        );
        // Paths are kept verbatim, newline included.
        assert_eq!(
            parse_merge_tree(1, &format!("{tree}\0a\nb\0\0"), "").unwrap(),
            MergeTreeOutcome::Conflict {
                tree: tree.clone(),
                paths: vec!["a\nb".to_string()]
            }
        );
        // Strict framing: a missing tree terminator, a missing separator, or
        // unterminated messages are truncation, never a shorter path list.
        for (label, stdout, expect) in [
            ("bare tree", tree.clone(), "tree oid is not NUL-terminated"),
            (
                "no separator",
                format!("{tree}\0a\nb\0"),
                "missing its NUL terminator or section separator",
            ),
            (
                "cut path",
                format!("{tree}\0a\0b"),
                "missing its NUL terminator or section separator",
            ),
            (
                "cut message",
                format!("{tree}\0a\0\0msg"),
                "messages are not NUL-terminated",
            ),
        ] {
            let error = parse_merge_tree(1, &stdout, "").unwrap_err();
            assert!(error.to_string().contains(expect), "{label}: {error}");
        }
    }

    // --- parser byte caps (THE-383) ---

    #[test]
    fn commit_metas_caps_exact_and_over() {
        for count in [1usize, 3] {
            let input = meta_records(count).concat();
            let total = input.len();
            let longest = input.split('\0').map(str::len).max().unwrap();
            assert_eq!(
                parse_commit_metas_with_limits(&input, total, longest)
                    .unwrap()
                    .len(),
                count
            );
            let over = parse_commit_metas_with_limits(&input, total - 1, longest)
                .unwrap_err()
                .to_string();
            assert!(over.contains("whole-output cap"), "{over}");
            let field = parse_commit_metas_with_limits(&input, total, longest - 1)
                .unwrap_err()
                .to_string();
            assert!(field.contains("per-field cap"), "{field}");
        }
    }

    #[test]
    fn commit_metas_caps_field_in_middle_fails_whole_parse() {
        let records = meta_records(3);
        let input = format!(
            "{}{}{}",
            records[0],
            meta_with(5, &"x".repeat(200)),
            records[2]
        );
        assert_eq!(
            parse_commit_metas_with_limits(&input, usize::MAX, usize::MAX)
                .unwrap()
                .len(),
            3
        );
        let error = parse_commit_metas_with_limits(&input, usize::MAX, 100)
            .unwrap_err()
            .to_string();
        assert!(error.contains("per-field cap"), "{error}");
    }

    #[test]
    fn commit_metas_caps_thousand_records_stay_ok_under_real_caps() {
        let input = meta_records(1000).concat();
        assert_eq!(parse_commit_metas(&input).unwrap().len(), 1000);
    }
}
