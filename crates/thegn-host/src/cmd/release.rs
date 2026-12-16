//! `thegn release prepare` — the release bump as a verb.
//!
//! A thin shell over [`thegn_core::release_bump`]: it reads `Cargo.toml`,
//! `Cargo.lock`, `README.md` and `CHANGELOG.md` in the current worktree, applies
//! the pure rewrites, and writes the four files back. It never commits, tags or
//! pushes — the caller commits the result.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use thegn_core::outln;
use thegn_core::release_bump::{
    self, BumpKind, BumpPlan, bump_cargo_lock, bump_cargo_toml, bump_changelog, bump_readme,
    workspace_version,
};
use thegn_core::remote::{GITLOC_READ_DEADLINE, GitLoc};

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bump {
    Alpha,
    Beta,
    Rc,
    Patch,
}

impl From<Bump> for BumpKind {
    fn from(b: Bump) -> Self {
        match b {
            Bump::Alpha => BumpKind::Alpha,
            Bump::Beta => BumpKind::Beta,
            Bump::Rc => BumpKind::Rc,
            Bump::Patch => BumpKind::Patch,
        }
    }
}

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// Bump the workspace version and the files that mention it (no commit).
    ///
    /// Rewrites `Cargo.toml`, `Cargo.lock`, `README.md` and `CHANGELOG.md` in
    /// the current worktree, which must be clean. Does not commit, tag or push.
    Prepare {
        /// Which release step to take.
        #[arg(long, value_enum)]
        bump: Bump,
        /// Ref to cut the release branch from (default: HEAD).
        #[arg(long, default_value = "HEAD")]
        from: String,
        /// Branch to work on (default: `tg/release-<new version>`). Created
        /// from `--from` when it is not the current branch.
        #[arg(long)]
        branch: Option<String>,
        /// Changelog date, `YYYY-MM-DD` (default: today).
        #[arg(long)]
        date: Option<String>,
        /// Take `Cargo.lock` from another worktree (a directory, or a lock
        /// file path) before bumping.
        #[arg(long)]
        lock_from: Option<PathBuf>,
        /// Show what would change without touching anything.
        #[arg(long)]
        dry_run: bool,
        /// Emit one JSON object instead of the human summary.
        #[arg(long)]
        json: bool,
    },
}

pub fn run(action: Action) -> Result<()> {
    match action {
        Action::Prepare {
            bump,
            from,
            branch,
            date,
            lock_from,
            dry_run,
            json,
        } => prepare(PrepareOpts {
            kind: bump.into(),
            from,
            branch,
            date,
            lock_from,
            dry_run,
            json,
        }),
    }
}

struct PrepareOpts {
    kind: BumpKind,
    from: String,
    branch: Option<String>,
    date: Option<String>,
    lock_from: Option<PathBuf>,
    dry_run: bool,
    json: bool,
}

const FILES: [&str; 4] = ["Cargo.toml", "Cargo.lock", "README.md", "CHANGELOG.md"];

fn valid_date(s: &str) -> bool {
    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok()
}

/// Where the pre-bump file text comes from, pinned to a verified commit so a
/// moving ref cannot change the release base partway through preparation.
struct Source<'a> {
    root: &'a Path,
    from: &'a str,
}

impl Source<'_> {
    fn read(&self, name: &str) -> Result<String> {
        show(self.root, self.from, name)
    }
}

/// `git show <rev>:<name>` verbatim (the trimming helpers would drop the
/// trailing newline).
#[expect(
    clippy::disallowed_methods,
    reason = "one waited `git show` that must return untrimmed bytes"
)]
fn show(root: &Path, rev: &str, name: &str) -> Result<String> {
    let spec = format!("{rev}:{name}");
    thegn_core::util::note_core_git_spawn_at_site();
    let out = thegn_core::util::git_cmd(root)
        .args(["show", &spec])
        .output()
        .with_context(|| format!("running `git show {spec}`"))?;
    if !out.status.success() {
        bail!("`git show {spec}` failed: is `{rev}` a valid ref?");
    }
    String::from_utf8(out.stdout).with_context(|| format!("{spec} is not UTF-8"))
}

fn lock_path(p: &Path) -> PathBuf {
    if p.is_dir() {
        p.join("Cargo.lock")
    } else {
        p.to_path_buf()
    }
}

fn git_text(root: &Path, args: &[&str]) -> Result<String> {
    GitLoc::Local(root.to_path_buf())
        .git_text(args)
        .map_err(|error| anyhow::anyhow!("git {}: {error}", args.join(" ")))
}

fn git_success(root: &Path, args: &[&str]) -> Result<()> {
    let cancel = AtomicBool::new(false);
    let outcome = GitLoc::Local(root.to_path_buf()).git_run(
        args,
        &thegn_core::git_run::GitPolicy::read(GITLOC_READ_DEADLINE),
        &cancel,
    );
    if outcome.is_success() {
        Ok(())
    } else {
        bail!("git {}: {outcome}", args.join(" "))
    }
}

fn release_root(cwd: &Path) -> Result<PathBuf> {
    use thegn_core::util::GitPathError;
    thegn_core::util::git_out_path(cwd, &["rev-parse", "--show-toplevel"]).map_err(|e| match e {
        GitPathError::Empty => anyhow::anyhow!("not inside a git worktree"),
        e => anyhow::Error::new(e).context("git rev-parse --show-toplevel"),
    })
}

/// Resolve `--from` to an immutable commit before reading release files.
fn resolve_from(root: &Path, from: &str) -> Result<String> {
    if from.is_empty() || from.starts_with('-') {
        bail!("--from `{from}` is not a ref");
    }
    git_text(
        root,
        &["rev-parse", "--verify", &format!("{from}^{{commit}}")],
    )
    .with_context(|| format!("resolving --from {from}"))
}

/// Refuse a `--from` the run cannot honour. The files are read from `--from`
/// but written into the checkout, and the checkout only moves to `--from` when
/// a new branch is created; working on the current branch from a different
/// commit would silently overwrite it with the other commit's files.
fn check_from(root: &Path, from_commit: &str, target: &str, current: &str) -> Result<()> {
    if target != current {
        return Ok(());
    }
    let head =
        git_text(root, &["rev-parse", "--verify", "HEAD^{commit}"]).context("resolving HEAD")?;
    if head != from_commit {
        bail!(
            "--from {from_commit} is not the current commit, but branch {target} is already checked out; \
             pass a new --branch to cut it from {from_commit}, or check out {from_commit} first"
        );
    }
    Ok(())
}

fn prepare(o: PrepareOpts) -> Result<()> {
    let cwd = std::env::current_dir().context("reading the current directory")?;
    let root = release_root(&cwd)?;
    prepare_at(root, o)
}

fn prepare_at(root: PathBuf, o: PrepareOpts) -> Result<()> {
    let date = match o.date {
        Some(d) if valid_date(&d) => d,
        Some(d) => bail!("--date `{d}` is not YYYY-MM-DD"),
        None => chrono::Local::now().format("%Y-%m-%d").to_string(),
    };
    let status =
        git_text(&root, &["status", "--porcelain"]).context("reading git worktree status")?;
    if !status.is_empty() {
        bail!("the worktree is not clean; commit or stash first");
    }
    let current = git_text(&root, &["rev-parse", "--abbrev-ref", "HEAD"])
        .context("could not read the current branch")?;
    if current.is_empty() {
        bail!("could not read the current branch: Git returned no branch name");
    }

    // Resolve and validate the source before any release-file read. All later
    // reads, checks, and branch creation use this immutable commit id.
    let from_commit = resolve_from(&root, &o.from)?;

    // Compute every output before touching git or the disk: a refusal must
    // leave the worktree and branch list exactly as they were.
    let src = Source {
        root: &root,
        from: &from_commit,
    };
    let old = workspace_version(&src.read("Cargo.toml")?)?;
    let new = old.next(o.kind)?;
    let target = o.branch.unwrap_or_else(|| format!("tg/release-{new}"));
    check_from(&root, &from_commit, &target, &current)?;
    let plan = BumpPlan {
        old: old.clone(),
        new: new.clone(),
        today: date.clone(),
    };
    let lock_src = src.read("Cargo.lock")?;
    let lock_text = match &o.lock_from {
        Some(p) => std::fs::read_to_string(lock_path(p))
            .with_context(|| format!("reading Cargo.lock from {}", p.display()))?,
        None => lock_src.clone(),
    };
    let befores = [
        src.read("Cargo.toml")?,
        lock_src,
        src.read("README.md")?,
        src.read("CHANGELOG.md")?,
    ];
    let outputs = [
        bump_cargo_toml(&befores[0], &plan)?,
        bump_cargo_lock(&lock_text, &plan)?,
        bump_readme(&befores[2], &plan)?,
        bump_changelog(&befores[3], &old, &new, &date)?,
    ];

    let mut changed = Vec::new();
    let mut writes = Vec::new();
    for ((name, before), text) in FILES.iter().zip(&befores).zip(&outputs) {
        if before != text {
            changed.push(*name);
            writes.push((*name, text.as_str()));
        }
    }
    if !o.dry_run {
        let created = target != current;
        stage_switch_replace(&root, &writes, || {
            if created {
                git_success(&root, &["switch", "-c", &target, &from_commit])
                    .with_context(|| format!("creating release branch {target}"))?;
            }
            Ok(())
        })
        .map_err(|error| replacement_refusal(&target, created, error))?;
    }
    report(&old, &new, &target, &changed, o.dry_run, o.json);
    Ok(())
}

struct StagedReleaseFile {
    name: &'static str,
    destination: PathBuf,
    temp: tempfile::NamedTempFile,
}

#[derive(Debug)]
struct ReplacementFailure {
    failed: &'static str,
    replaced: Vec<&'static str>,
}

impl std::fmt::Display for ReplacementFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "replacing {}", self.failed)
    }
}

impl std::error::Error for ReplacementFailure {}

/// Stage every sibling file, then switch branches, then replace the originals.
/// A staging failure therefore leaves the user's branch and working files alone.
fn stage_switch_replace(
    root: &Path,
    files: &[(&'static str, &str)],
    switch: impl FnOnce() -> Result<()>,
) -> std::result::Result<(), anyhow::Error> {
    let staged = stage_release_files(root, files)?;
    switch()?;
    replace_staged_release_files(staged).map_err(anyhow::Error::new)
}

fn stage_release_files(
    root: &Path,
    files: &[(&'static str, &str)],
) -> Result<Vec<StagedReleaseFile>> {
    use std::io::Write as _;
    let mut staged = Vec::with_capacity(files.len());
    for (name, text) in files {
        let dest = root.join(name);
        let dir = dest.parent().unwrap_or(root);
        let mut tmp = tempfile::Builder::new()
            .prefix(&format!(".{name}."))
            .suffix(".tg-release")
            .tempfile_in(dir)
            .with_context(|| format!("staging {name}: nothing was written"))?;
        tmp.write_all(text.as_bytes())
            .and_then(|()| tmp.as_file().sync_all())
            .with_context(|| format!("staging {name}: nothing was written"))?;
        if let Ok(meta) = std::fs::metadata(&dest) {
            std::fs::set_permissions(tmp.path(), meta.permissions())
                .with_context(|| format!("staging {name}: nothing was written"))?;
        }
        staged.push(StagedReleaseFile {
            name,
            destination: dest,
            temp: tmp,
        });
    }
    Ok(staged)
}

/// Replace staged files in order. A late rename can leave earlier replacements
/// in place, so the returned error records the failed and completed file names.
fn replace_staged_release_files(
    staged: Vec<StagedReleaseFile>,
) -> std::result::Result<(), ReplacementFailure> {
    let mut replaced: Vec<&str> = Vec::new();
    for file in staged {
        if file.temp.persist(&file.destination).is_err() {
            return Err(ReplacementFailure {
                failed: file.name,
                replaced,
            });
        }
        replaced.push(file.name);
    }
    Ok(())
}

fn replacement_refusal(branch: &str, created: bool, failure: anyhow::Error) -> anyhow::Error {
    if let Some(failure) = failure.downcast_ref::<ReplacementFailure>() {
        let branch = thegn_core::terminal_text::display_text(branch);
        let replaced = if failure.replaced.is_empty() {
            "no files were replaced".to_string()
        } else {
            format!("already replaced: {}", failure.replaced.join(", "))
        };
        let branch_state = if created {
            "created and checked out"
        } else {
            "checked out"
        };
        return crate::public_refusal(format!(
            "release branch {branch} was {branch_state}; could not replace {}; {replaced}",
            failure.failed
        ));
    }
    failure
}

fn report(
    old: &release_bump::Version,
    new: &release_bump::Version,
    branch: &str,
    changed: &[&str],
    dry_run: bool,
    json: bool,
) {
    if json {
        let v = serde_json::json!({
            "old": old.to_string(),
            "new": new.to_string(),
            "branch": branch,
            "files": changed,
            "dry_run": dry_run,
            "committed": false,
        });
        outln!("{v}");
        return;
    }
    let verb = if dry_run { "would change" } else { "changed" };
    outln!("release prepare: {old} -> {new} (branch {branch})");
    for f in changed {
        outln!("  {verb}: {f}");
    }
    if dry_run {
        outln!("dry run: nothing was written");
    } else {
        outln!("nothing was committed, tagged or pushed; review and commit the result");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bump_maps_to_core_kind() {
        assert_eq!(BumpKind::from(Bump::Alpha), BumpKind::Alpha);
        assert_eq!(BumpKind::from(Bump::Beta), BumpKind::Beta);
        assert_eq!(BumpKind::from(Bump::Rc), BumpKind::Rc);
        assert_eq!(BumpKind::from(Bump::Patch), BumpKind::Patch);
    }

    #[test]
    fn staging_failure_keeps_branch_and_files_untouched() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("Cargo.toml"), "old toml").unwrap();
        std::fs::write(t.path().join("Cargo.lock"), "old lock").unwrap();
        git_success(t.path(), &["init", "-q"]).unwrap();
        git_success(t.path(), &["config", "user.email", "test@example.invalid"]).unwrap();
        git_success(t.path(), &["config", "user.name", "Test"]).unwrap();
        git_success(t.path(), &["add", "Cargo.toml", "Cargo.lock"]).unwrap();
        git_success(t.path(), &["commit", "-qm", "initial"]).unwrap();
        let branch_before = git_text(t.path(), &["branch", "--show-current"]).unwrap();
        let mut switched = false;
        // The third output's directory does not exist, so staging it fails
        // before the callback can switch branches.
        let err = stage_switch_replace(
            t.path(),
            &[
                ("Cargo.toml", "new toml"),
                ("Cargo.lock", "new lock"),
                ("missing/README.md", "new readme"),
            ],
            || {
                switched = true;
                git_success(t.path(), &["switch", "-c", "release-test", "HEAD"])
            },
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("missing/README.md"), "{err:#}");
        assert!(!switched);
        assert_eq!(
            git_text(t.path(), &["branch", "--show-current"]).unwrap(),
            branch_before
        );
        assert_eq!(
            std::fs::read_to_string(t.path().join("Cargo.toml")).unwrap(),
            "old toml"
        );
        assert_eq!(
            std::fs::read_to_string(t.path().join("Cargo.lock")).unwrap(),
            "old lock"
        );
        let leftovers: Vec<_> = std::fs::read_dir(t.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|n| n.to_string_lossy().ends_with(".tg-release"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn late_replacement_failure_is_a_public_refusal_with_partial_state() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("Cargo.toml"), "old toml").unwrap();
        std::fs::create_dir(t.path().join("README.md")).unwrap();
        let err = stage_switch_replace(
            t.path(),
            &[("Cargo.toml", "new toml"), ("README.md", "new readme")],
            || Ok(()),
        )
        .unwrap_err();
        let refusal = replacement_refusal("tg/release-1.2.3", true, err);
        let diagnostic = crate::user_error_message(&refusal);
        assert!(diagnostic.contains("release branch tg/release-1.2.3 was created and checked out"));
        assert!(diagnostic.contains("could not replace README.md"));
        assert!(diagnostic.contains("already replaced: Cargo.toml"));
        assert_eq!(
            std::fs::read_to_string(t.path().join("Cargo.toml")).unwrap(),
            "new toml"
        );
    }

    #[test]
    fn staged_replacement_updates_every_file_and_keeps_permissions() {
        let t = tempfile::tempdir().unwrap();
        let readme = t.path().join("README.md");
        std::fs::write(&readme, "old").unwrap();
        if crate::platform::test_mode_bits_supported() {
            crate::platform::test_set_mode(&readme, 0o644).unwrap();
        }
        stage_switch_replace(
            t.path(),
            &[("README.md", "new"), ("CHANGELOG.md", "log")],
            || Ok(()),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&readme).unwrap(), "new");
        assert_eq!(
            std::fs::read_to_string(t.path().join("CHANGELOG.md")).unwrap(),
            "log"
        );
        if crate::platform::test_mode_bits_supported() {
            assert_eq!(thegn_core::fsperm::mode_bits(&readme).unwrap(), Some(0o644));
        }
    }

    #[test]
    fn date_validation() {
        assert!(valid_date("2026-11-12"));
        assert!(!valid_date("2026-13-01"));
        assert!(!valid_date("tomorrow"));
    }

    #[test]
    fn lock_path_accepts_dir_or_file() {
        let t = tempfile::tempdir().unwrap();
        assert_eq!(lock_path(t.path()), t.path().join("Cargo.lock"));
        let f = t.path().join("x.lock");
        assert_eq!(lock_path(&f), f);
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "creates an isolated git repository fixture"
    )]
    fn show_reads_a_verified_commit_and_fails_outside_a_repo() {
        let t = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = thegn_core::util::git_cmd(t.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(t.path().join("README.md"), "hi\n").unwrap();
        git(&["add", "README.md"]);
        git(&["commit", "-q", "-m", "fixture"]);
        let commit = git(&["rev-parse", "HEAD"]);
        let src = Source {
            root: t.path(),
            from: &commit,
        };
        assert_eq!(src.read("README.md").unwrap(), "hi\n");
        let err = show(tempfile::tempdir().unwrap().path(), &commit, "README.md").unwrap_err();
        assert!(err.to_string().contains("git show"));
    }

    #[test]
    fn git_text_reports_a_git_failure_instead_of_an_empty_answer() {
        let t = tempfile::tempdir().unwrap();
        let err = git_text(t.path(), &["rev-parse", "--show-toplevel"]).unwrap_err();
        assert!(
            err.to_string().contains("git rev-parse --show-toplevel"),
            "{err}"
        );
        assert!(!err.to_string().is_empty());
    }

    #[test]
    fn release_root_errors_outside_a_repo() {
        let t = tempfile::tempdir().unwrap();
        let err = release_root(t.path()).unwrap_err();
        assert!(
            err.to_string().contains("git rev-parse --show-toplevel"),
            "{err}"
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "creates an isolated git repository fixture"
    )]
    fn from_another_commit_is_refused_on_the_current_branch() {
        let t = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = thegn_core::util::git_cmd(t.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "one"]);
        let first = git(&["rev-parse", "HEAD"]);
        git(&["commit", "-q", "--allow-empty", "-m", "two"]);
        let second = git(&["rev-parse", "HEAD"]);

        let first_commit = resolve_from(t.path(), &first).unwrap();
        let second_commit = resolve_from(t.path(), &second).unwrap();
        let err = check_from(t.path(), &first_commit, "main", "main").unwrap_err();
        assert!(err.to_string().contains("not the current commit"), "{err}");
        // A ref naming the current commit, plain HEAD, or a new branch is fine.
        check_from(t.path(), &second_commit, "main", "main").unwrap();
        check_from(
            t.path(),
            &resolve_from(t.path(), "HEAD").unwrap(),
            "main",
            "main",
        )
        .unwrap();
        check_from(t.path(), &first_commit, "tg/release-x", "main").unwrap();
        // Option-shaped refs never reach git.
        let err = resolve_from(t.path(), "--output=x").unwrap_err();
        assert!(err.to_string().contains("is not a ref"), "{err}");
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "creates an isolated git repository fixture"
    )]
    fn prepare_rejects_option_shaped_from_before_touching_checkout() {
        let t = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = thegn_core::util::git_cmd(t.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "fixture"]);
        let head_before = git(&["rev-parse", "HEAD"]);
        let status_before = git(&["status", "--porcelain"]);
        let branches_before = git(&["branch", "--list"]);
        let error = prepare_at(
            t.path().to_path_buf(),
            PrepareOpts {
                kind: BumpKind::Alpha,
                from: "--output=release-attack".to_string(),
                branch: None,
                date: Some("2026-12-12".to_string()),
                lock_from: None,
                dry_run: true,
                json: false,
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("is not a ref"), "{error}");
        assert_eq!(git(&["rev-parse", "HEAD"]), head_before);
        assert_eq!(git(&["status", "--porcelain"]), status_before);
        assert_eq!(git(&["branch", "--list"]), branches_before);
        assert!(!t.path().join("release-attack:Cargo.toml").exists());
    }

    #[test]
    fn git_success_reports_a_git_failure() {
        let t = tempfile::tempdir().unwrap();
        let err = git_success(t.path(), &["switch", "-c", "release", "HEAD"]).unwrap_err();
        assert!(
            err.to_string().contains("git switch -c release HEAD"),
            "{err}"
        );
    }
}
