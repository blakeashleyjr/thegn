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

/// Where the pre-bump file text comes from: the checkout (`--from HEAD`) or
/// the named ref via `git show`, so nothing is switched before the rewrites
/// are known to succeed.
struct Source<'a> {
    root: &'a Path,
    from: &'a str,
}

impl Source<'_> {
    fn read(&self, name: &str) -> Result<String> {
        if self.from == "HEAD" {
            return read(self.root, name);
        }
        show(self.root, self.from, name)
    }
}

fn read(root: &Path, name: &str) -> Result<String> {
    std::fs::read_to_string(root.join(name)).with_context(|| format!("reading {name}"))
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

fn prepare(o: PrepareOpts) -> Result<()> {
    let cwd = std::env::current_dir().context("reading the current directory")?;
    let root = release_root(&cwd)?;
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

    // Compute every output before touching git or the disk: a refusal must
    // leave the worktree and branch list exactly as they were.
    let src = Source {
        root: &root,
        from: &o.from,
    };
    let old = workspace_version(&src.read("Cargo.toml")?)?;
    let new = old.next(o.kind)?;
    let target = o.branch.unwrap_or_else(|| format!("tg/release-{new}"));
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
        if created {
            git_success(&root, &["switch", "-c", &target, &o.from])
                .with_context(|| format!("creating release branch {target}"))?;
        }
        write_all_or_none(&root, &writes).with_context(|| {
            if created {
                format!("release branch {target} was created and is checked out")
            } else {
                format!("on branch {target}")
            }
        })?;
    }
    report(&old, &new, &target, &changed, o.dry_run, o.json);
    Ok(())
}

/// Write every `(name, text)` under `root` so that either all of them land or
/// none do: each output goes to a sibling temp file first (keeping the
/// original's permissions), and only once every temp write succeeded are they
/// renamed into place. A failure before the renames leaves every file
/// untouched; a rename failure names the files already replaced.
fn write_all_or_none(root: &Path, files: &[(&str, &str)]) -> Result<()> {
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
        staged.push((*name, dest, tmp));
    }
    let mut replaced: Vec<&str> = Vec::new();
    for (name, dest, tmp) in staged {
        if let Err(error) = tmp.persist(&dest) {
            let done = if replaced.is_empty() {
                "no file was replaced".to_string()
            } else {
                format!("already replaced: {}", replaced.join(", "))
            };
            return Err(
                anyhow::Error::new(error.error).context(format!("replacing {name} ({done})"))
            );
        }
        replaced.push(name);
    }
    Ok(())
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
    fn write_all_or_none_leaves_every_file_untouched_when_one_write_fails() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("Cargo.toml"), "old toml").unwrap();
        std::fs::write(t.path().join("Cargo.lock"), "old lock").unwrap();
        // The third output's directory does not exist, so staging it fails
        // after the first two outputs were prepared.
        let err = write_all_or_none(
            t.path(),
            &[
                ("Cargo.toml", "new toml"),
                ("Cargo.lock", "new lock"),
                ("missing/README.md", "new readme"),
            ],
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("missing/README.md"), "{err:#}");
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
    fn write_all_or_none_replaces_every_file_and_keeps_permissions() {
        let t = tempfile::tempdir().unwrap();
        let readme = t.path().join("README.md");
        std::fs::write(&readme, "old").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&readme, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        write_all_or_none(t.path(), &[("README.md", "new"), ("CHANGELOG.md", "log")]).unwrap();
        assert_eq!(std::fs::read_to_string(&readme).unwrap(), "new");
        assert_eq!(
            std::fs::read_to_string(t.path().join("CHANGELOG.md")).unwrap(),
            "log"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&readme).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o644);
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
    fn read_reports_missing_file() {
        let t = tempfile::tempdir().unwrap();
        let err = read(t.path(), "Cargo.toml").unwrap_err();
        assert!(err.to_string().contains("Cargo.toml"));
    }

    #[test]
    fn show_fails_outside_a_repo_and_source_reads_disk_for_head() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("README.md"), "hi\n").unwrap();
        let src = Source {
            root: t.path(),
            from: "HEAD",
        };
        assert_eq!(src.read("README.md").unwrap(), "hi\n");
        let other = Source {
            root: t.path(),
            from: "no-such-ref",
        };
        let err = other.read("README.md").unwrap_err();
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
    fn git_success_reports_a_git_failure() {
        let t = tempfile::tempdir().unwrap();
        let err = git_success(t.path(), &["switch", "-c", "release", "HEAD"]).unwrap_err();
        assert!(
            err.to_string().contains("git switch -c release HEAD"),
            "{err}"
        );
    }
}
