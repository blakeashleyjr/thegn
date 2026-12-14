//! `thegn release cut`, `thegn release train` and `thegn release status`.
//!
//! S1 takes a bump through cut, bump and changelog into a recorded candidate.
//! The per-release state file (`<state>/thegn/release-train/<tag>.json`, written
//! atomically) records pinned inputs and progress so `--resume` continues at
//! the first unfinished local stage. The decisions themselves live in
//! [`thegn_core::release_train`]; this module only gathers facts and runs git.
//!
//! Gate, land, push, tag, publication, retry and tap belong to later slices.
//! This module stops at gate and makes no target-ref or remote writes.

use anyhow::{Context, Result, anyhow, bail};
use std::path::{Path, PathBuf};
use std::process::Command;
use thegn_core::outln;
use thegn_core::release_bump::{
    BumpKind, BumpPlan, Version, bump_cargo_lock, bump_cargo_toml, bump_changelog, bump_readme,
    workspace_version,
};
use thegn_core::release_train::{self as train, Stage, StageOutcome, StageRunner, TrainState};

/// The files the bump stage rewrites and commits.
const BUMP_FILES: [&str; 4] = ["Cargo.toml", "Cargo.lock", "README.md", "CHANGELOG.md"];

/// Arguments of `thegn release cut`.
#[derive(clap::Args, Clone, Debug)]
pub struct CutArgs {
    /// Which release step to take.
    #[arg(long, value_enum)]
    pub bump: super::release::Bump,
    /// Ref to cut the integration branch from.
    #[arg(long, default_value = "main")]
    pub from: String,
    /// Merge this line into the integration branch (repeatable, in order).
    #[arg(long = "merge", value_name = "REF")]
    pub merges: Vec<String>,
    /// Integration branch name (default: `tg/release-<new version>`).
    #[arg(long)]
    pub branch: Option<String>,
    /// Changelog date, `YYYY-MM-DD` (default: today).
    #[arg(long)]
    pub date: Option<String>,
    /// Markdown spliced into the new changelog section when it is empty.
    #[arg(long, value_name = "FILE")]
    pub notes: Option<PathBuf>,
    /// Emit one JSON object instead of the human summary.
    #[arg(long)]
    pub json: bool,
}

/// Arguments of `thegn release train`.
#[derive(clap::Args, Clone, Debug)]
pub struct TrainArgs {
    /// Which release step to take (required for a new train).
    #[arg(long, value_enum, required_unless_present = "resume")]
    pub bump: Option<super::release::Bump>,
    /// Resume a recorded train (the newest one when TAG is omitted).
    #[arg(long, value_name = "TAG", num_args = 0..=1, conflicts_with = "bump")]
    pub resume: Option<Option<String>>,
    /// Ref to cut the integration branch from.
    #[arg(long, default_value = "main")]
    pub from: String,
    /// Merge this line into the integration branch (repeatable, in order).
    #[arg(long = "merge", value_name = "REF")]
    pub merges: Vec<String>,
    /// Markdown spliced into the new changelog section when it is empty.
    #[arg(long, value_name = "FILE")]
    pub notes: Option<PathBuf>,
    /// Changelog date, `YYYY-MM-DD` (default: today).
    #[arg(long)]
    pub date: Option<String>,
    /// Allowed release tags (default: alpha tags only).
    #[arg(long, value_name = "REGEX")]
    pub tag_pattern: Option<String>,
    /// Run the build-admission, publish and verify stages.
    #[arg(long)]
    pub publish: bool,
    /// Run the Homebrew tap stage.
    #[arg(long)]
    pub tap: bool,
    /// Print the stages and the next action without acting.
    #[arg(long)]
    pub dry_run: bool,
}

/// Arguments of `thegn release status`.
#[derive(clap::Args, Clone, Debug)]
pub struct StatusArgs {
    /// The release tag (default: the newest recorded train).
    pub tag: Option<String>,
    /// Emit the stable JSON document instead of text.
    #[arg(long)]
    pub json: bool,
}

// ---- git ------------------------------------------------------------------

/// A git invocation whose exact argv can be inspected by tests.
struct GitCall {
    args: Vec<String>,
}

impl GitCall {
    fn new<S: AsRef<str>>(args: &[S]) -> GitCall {
        GitCall {
            args: args.iter().map(|a| a.as_ref().to_string()).collect(),
        }
    }

    fn command(&self, root: &Path) -> Command {
        let mut cmd = thegn_core::util::git_cmd(root);
        self.apply(&mut cmd);
        cmd
    }

    /// Add this call's arguments to `cmd`.
    fn apply(&self, cmd: &mut Command) {
        cmd.args(&self.args);
    }

    /// Run it; stdout (trimmed) on success, stderr plus stdout on failure.
    #[expect(
        clippy::disallowed_methods,
        reason = "off-loop CLI path: release git writes are not bounded reads"
    )]
    fn run(&self, root: &Path) -> std::result::Result<String, String> {
        thegn_core::util::note_core_git_spawn_at_site();
        let out = self
            .command(root)
            .output()
            .map_err(|e| format!("git {}: could not run git: {e}", self.args.join(" ")))?;
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).trim().to_string());
        }
        Err(format!(
            "git {} failed ({}): {}{}",
            self.args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim(),
            String::from_utf8_lossy(&out.stdout).trim()
        ))
    }
}

fn git(root: &Path, args: &[&str]) -> Result<String> {
    GitCall::new(args).run(root).map_err(|e| anyhow!(e))
}

/// `Some(output)` on success, `None` on failure (for existence probes).
fn git_ok(root: &Path, args: &[&str]) -> Option<String> {
    GitCall::new(args).run(root).ok()
}

fn rev(root: &Path, spec: &str) -> Option<String> {
    git_ok(
        root,
        &["rev-parse", "-q", "--verify", "--end-of-options", spec],
    )
    .filter(|s| !s.is_empty())
}

fn resolve_commit(root: &Path, reference: &str) -> Result<String> {
    let spec = format!("{reference}^{{commit}}");
    git(root, &["rev-parse", "--verify", "--end-of-options", &spec])
        .with_context(|| format!("resolving release ref {reference}"))
}

fn show(root: &Path, rev: &str, name: &str) -> Result<String> {
    // `git show` through the helper trims; the rewrites need the exact text,
    // so restore the trailing newline every tracked file here ends with.
    let spec = format!("{rev}:{name}");
    let text = git(root, &["show", "--end-of-options", &spec])?;
    Ok(format!("{text}\n"))
}

fn valid_date(s: &str) -> bool {
    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok()
}

fn resolve_date(date: Option<String>) -> Result<String> {
    match date {
        Some(d) if valid_date(&d) => Ok(d),
        Some(d) => bail!("--date `{d}` is not YYYY-MM-DD"),
        None => Ok(chrono::Local::now().format("%Y-%m-%d").to_string()),
    }
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

// ---- cut / bump / changelog ------------------------------------------------

/// The inputs the first three stages share.
struct CutPlan {
    from: String,
    base_sha: String,
    merges: Vec<String>,
    merge_shas: Vec<String>,
    branch: String,
    old: Version,
    new: Version,
    date: String,
    notes: Option<String>,
}

impl CutPlan {
    fn compute(
        root: &Path,
        kind: BumpKind,
        from: &str,
        merges: Vec<String>,
        branch: Option<String>,
        date: Option<String>,
        notes: Option<&Path>,
    ) -> Result<CutPlan> {
        let date = resolve_date(date)?;
        let base_sha = resolve_commit(root, from)?;
        let old = workspace_version(&show(root, &base_sha, "Cargo.toml")?)?;
        let new = old.next(kind)?;
        let merge_shas = merges
            .iter()
            .map(|reference| resolve_commit(root, reference))
            .collect::<Result<Vec<_>>>()?;
        let notes = notes
            .map(|p| std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display())))
            .transpose()?;
        Ok(CutPlan {
            from: from.to_string(),
            base_sha,
            merges,
            merge_shas,
            branch: branch.unwrap_or_else(|| format!("tg/release-{new}")),
            old,
            new,
            date,
            notes,
        })
    }
}

fn require_clean(root: &Path) -> Result<()> {
    if !git(root, &["status", "--porcelain"])?.is_empty() {
        bail!("the worktree is not clean; commit or stash first");
    }
    Ok(())
}

fn require_regular_release_file(root: &Path, name: &str) -> Result<()> {
    let path = root.join(name);
    let metadata = std::fs::symlink_metadata(&path)
        .with_context(|| format!("inspecting release file {name}"))?;
    if !metadata.file_type().is_file() {
        bail!("release file {name} must be a regular file, not a link or special file");
    }
    Ok(())
}

fn ensure_only_expected_changes(root: &Path, allowed: &[&str]) -> Result<()> {
    for args in [
        &["diff", "--name-only"][..],
        &["diff", "--cached", "--name-only"][..],
    ] {
        for path in git(root, args)?.lines() {
            if !allowed.contains(&path) {
                bail!("release stage found an unrelated changed or staged file: {path}");
            }
        }
    }
    Ok(())
}

/// Cut: the integration branch from `--from` plus each merge line. Done when
/// the branch already exists.
fn stage_cut(root: &Path, plan: &CutPlan) -> Result<StageOutcome> {
    stage_cut_with_resume(root, plan, false)
}

fn stage_cut_with_resume(root: &Path, plan: &CutPlan, is_resume: bool) -> Result<StageOutcome> {
    if plan.merges.len() != plan.merge_shas.len() {
        bail!("saved cut has a different number of merge refs and pinned commits");
    }
    if plan.branch.starts_with('-') || plan.branch.contains('\n') {
        bail!("invalid release branch name `{}`", plan.branch);
    }
    git(
        root,
        &["check-ref-format", &format!("refs/heads/{}", plan.branch)],
    )
    .with_context(|| format!("invalid release branch name `{}`", plan.branch))?;

    let completed_merges =
        if let Some(candidate) = rev(root, &format!("refs/heads/{}", plan.branch)) {
            if !is_resume {
                bail!("release branch {} already exists", plan.branch);
            }
            let rows = git(
                root,
                &[
                    "rev-list",
                    "--first-parent",
                    "--merges",
                    "--parents",
                    &format!("{}..{candidate}", plan.base_sha),
                ],
            )?;
            let rows: Vec<Vec<&str>> = rows
                .lines()
                .map(|line| line.split_whitespace().collect())
                .collect();
            let first_parent_count = git(
                root,
                &[
                    "rev-list",
                    "--first-parent",
                    "--count",
                    &format!("{}..{candidate}", plan.base_sha),
                ],
            )?
            .parse::<usize>()?;
            if rows.len() != first_parent_count || rows.len() > plan.merge_shas.len() {
                bail!(
                    "existing branch {} is not a complete prefix of this pinned cut",
                    plan.branch
                );
            }
            for (row, expected) in rows.iter().zip(&plan.merge_shas) {
                if row.len() != 3 || row.get(2).copied() != Some(expected.as_str()) {
                    bail!(
                        "existing branch {} contains a different merge than the pinned cut",
                        plan.branch
                    );
                }
            }
            require_clean(root)?;
            checkout(root, &plan.branch)?;
            rows.len()
        } else {
            require_clean(root)?;
            git(root, &["switch", "-c", &plan.branch, &plan.base_sha])
                .with_context(|| format!("creating {}", plan.branch))?;
            0
        };
    for (line, merge_sha) in plan
        .merges
        .iter()
        .zip(&plan.merge_shas)
        .skip(completed_merges)
    {
        if let Err(e) = git(root, &["merge", "--no-ff", "--no-edit", "--", merge_sha]) {
            // Leave nothing half-cut: the next run starts the cut again.
            for undo in [
                &["merge", "--abort"][..],
                &["switch", "--detach", &plan.base_sha],
                &["branch", "-D", &plan.branch],
            ] {
                if let Err(undo_error) = git(root, undo) {
                    tracing::warn!(target: "thegn::release", %undo_error, "could not undo the failed cut");
                }
            }
            return Err(e.context(format!("merging {line} into {}", plan.branch)));
        }
    }
    Ok(StageOutcome::Done)
}

fn checkout(root: &Path, branch: &str) -> Result<()> {
    let current = git(root, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    if current != branch {
        require_clean(root)?;
        git(root, &["switch", branch])?;
    }
    Ok(())
}

/// Bump: rewrite the version files through `release prepare`'s pure rewrites
/// and commit `chore(release): <version>`. Done when the branch already
/// carries the new version.
fn stage_bump(root: &Path, plan: &CutPlan) -> Result<StageOutcome> {
    let at_branch = workspace_version(&show(root, &plan.branch, "Cargo.toml")?)?;
    if at_branch == plan.new {
        return Ok(StageOutcome::Done);
    }
    if at_branch != plan.old {
        bail!(
            "{} is at version {at_branch}, expected {} before the bump",
            plan.branch,
            plan.old
        );
    }
    let current = git(root, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    if current != plan.branch {
        require_clean(root)?;
        checkout(root, &plan.branch)?;
    }
    for name in BUMP_FILES {
        require_regular_release_file(root, name)?;
    }
    let bump = BumpPlan {
        old: plan.old.clone(),
        new: plan.new.clone(),
        today: plan.date.clone(),
    };
    let originals = BUMP_FILES
        .iter()
        .map(|name| show(root, &plan.branch, name))
        .collect::<Result<Vec<_>>>()?;
    let read = |n: &str| {
        let index = BUMP_FILES
            .iter()
            .position(|file| *file == n)
            .ok_or_else(|| anyhow!("unexpected release file {n}"))?;
        Ok::<String, anyhow::Error>(originals[index].clone())
    };
    let outputs = [
        bump_cargo_toml(&read("Cargo.toml")?, &bump)?,
        bump_cargo_lock(&read("Cargo.lock")?, &bump)?,
        bump_readme(&read("README.md")?, &bump)?,
        bump_changelog(&read("CHANGELOG.md")?, &plan.old, &plan.new, &plan.date)?,
    ];
    ensure_only_expected_changes(root, &BUMP_FILES)?;
    for ((name, original), output) in BUMP_FILES.iter().zip(&originals).zip(&outputs) {
        let current = std::fs::read_to_string(root.join(name))
            .with_context(|| format!("reading release file {name}"))?;
        if current != *original && current != *output {
            bail!("{name} has edits that do not match this release plan; refusing to overwrite it");
        }
    }
    for (name, text) in BUMP_FILES.iter().zip(&outputs) {
        std::fs::write(root.join(name), text).with_context(|| format!("writing {name}"))?;
    }
    let mut add = vec!["add", "--"];
    add.extend(BUMP_FILES);
    git(root, &add)?;
    git(
        root,
        &[
            "commit",
            "-q",
            "-m",
            &format!("chore(release): {}", plan.new),
        ],
    )?;
    Ok(StageOutcome::Done)
}

/// Changelog: splice `--notes` into the new section when it is still empty,
/// then require the section to have entries (the publisher's preflight).
fn stage_changelog(root: &Path, plan: &CutPlan) -> Result<StageOutcome> {
    let version = plan.new.to_string();
    let committed = show(root, &plan.branch, "CHANGELOG.md")?;
    if !section_has_entries(&committed, &version)? {
        let Some(notes) = &plan.notes else {
            bail!(
                "CHANGELOG.md has no entries under `## [{version}]`; add them or pass --notes FILE"
            );
        };
        train::validate_release_notes(notes).map_err(|error| anyhow!(error))?;
        let current_branch = git(root, &["rev-parse", "--abbrev-ref", "HEAD"])?;
        if current_branch != plan.branch {
            require_clean(root)?;
            checkout(root, &plan.branch)?;
        }
        require_regular_release_file(root, "CHANGELOG.md")?;
        ensure_only_expected_changes(root, &["CHANGELOG.md"])?;
        let current =
            std::fs::read_to_string(root.join("CHANGELOG.md")).context("reading CHANGELOG.md")?;
        let spliced = train::splice_notes(&committed, &version, notes).map_err(|e| anyhow!(e))?;
        if current != committed && current != spliced {
            bail!(
                "CHANGELOG.md has edits that do not match this release plan; refusing to overwrite it"
            );
        }
        if current != spliced {
            std::fs::write(root.join("CHANGELOG.md"), &spliced).context("writing CHANGELOG.md")?;
        }
        git(root, &["add", "--", "CHANGELOG.md"])?;
        git(
            root,
            &[
                "commit",
                "-q",
                "-m",
                &format!("docs(changelog): notes for {version}"),
            ],
        )?;
    }
    Ok(StageOutcome::Done)
}

fn section_has_entries(changelog: &str, version: &str) -> Result<bool> {
    let heading = format!("## [{version}]");
    let mut lines = changelog.lines().skip_while(|l| !l.starts_with(&heading));
    if lines.next().is_none() {
        bail!("CHANGELOG.md has no `{heading}` section");
    }
    Ok(lines
        .take_while(|l| !l.starts_with("## ") && !(l.starts_with('[') && l.contains("]: ")))
        .any(|l| l.trim_start().starts_with("- ")))
}

/// `thegn release cut`: the first three train stages without a state file.
pub fn cut(args: CutArgs) -> Result<()> {
    let root = release_root()?;
    require_clean(&root)?;
    let plan = CutPlan::compute(
        &root,
        args.bump.into(),
        &args.from,
        args.merges,
        args.branch,
        args.date,
        args.notes.as_deref(),
    )?;
    if rev(&root, &format!("refs/heads/{}", plan.branch)).is_some() {
        bail!(
            "branch {} already exists; delete it or pass --branch",
            plan.branch
        );
    }
    stage_cut(&root, &plan)?;
    stage_bump(&root, &plan)?;
    stage_changelog(&root, &plan)?;
    let head = git(&root, &["rev-parse", &plan.branch])?;
    if args.json {
        let v = serde_json::json!({
            "old": plan.old.to_string(),
            "new": plan.new.to_string(),
            "branch": plan.branch,
            "from": plan.from,
            "merges": plan.merges,
            "commit": head,
        });
        outln!("{v}");
    } else {
        outln!(
            "release cut: {} -> {} on {} ({})",
            plan.old,
            plan.new,
            plan.branch,
            &head[..head.len().min(12)]
        );
        outln!(
            "standalone release cut has no resumable train state; the candidate is ready for a later gate/land slice"
        );
    }
    Ok(())
}

fn release_root() -> Result<PathBuf> {
    let cwd = std::env::current_dir().context("reading the current directory")?;
    thegn_core::util::git_out_path(&cwd, &["rev-parse", "--show-toplevel"])
        .map_err(|e| anyhow!("not inside a git worktree: {e}"))
}

fn repository_identity(root: &Path) -> Result<String> {
    let common = git(root, &["rev-parse", "--git-common-dir"])?;
    let path = PathBuf::from(common);
    let path = if path.is_absolute() {
        path
    } else {
        root.join(path)
    };
    Ok(std::fs::canonicalize(&path)
        .with_context(|| format!("resolving repository identity at {}", path.display()))?
        .to_string_lossy()
        .into_owned())
}

// ---- state file -------------------------------------------------------------

fn default_state_dir() -> PathBuf {
    thegn_core::util::xdg_state_home().join("thegn/release-train")
}

fn state_path(dir: &Path, tag: &str) -> PathBuf {
    dir.join(format!("{tag}.json"))
}

fn validate_tag_filename(tag: &str) -> Result<()> {
    if tag.is_empty()
        || tag == "."
        || tag == ".."
        || !tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'))
    {
        bail!("invalid release tag filename `{tag}`");
    }
    Ok(())
}

fn save_state(dir: &Path, state: &TrainState) -> Result<()> {
    validate_tag_filename(&state.tag)?;
    thegn_core::fsperm::ensure_private_dir(dir)
        .with_context(|| format!("securing {}", dir.display()))?;
    let bytes = serde_json::to_vec_pretty(state)?;
    let path = state_path(dir, &state.tag);
    thegn_core::fsperm::write_owner_only_atomic(&path, &bytes)
        .with_context(|| format!("writing {}", path.display()))
}

fn acquire_writer_guard(dir: &Path, tag: &str) -> Result<std::fs::File> {
    validate_tag_filename(tag)?;
    thegn_core::fsperm::ensure_private_dir(dir)
        .with_context(|| format!("securing {}", dir.display()))?;
    let path = dir.join(format!(".{tag}.lock"));
    let file = match thegn_core::fsperm::open_regular_file_nofollow(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match thegn_core::fsperm::create_owner_only_exclusive(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    thegn_core::fsperm::open_regular_file_nofollow(&path)?
                }
                Err(error) => return Err(error.into()),
            }
        }
        Err(error) => return Err(error.into()),
    };
    file.lock()
        .with_context(|| format!("locking release train {tag}"))?;
    Ok(file)
}

fn load_state(dir: &Path, tag: Option<&str>) -> Result<TrainState> {
    let filename = match tag {
        Some(t) => {
            validate_tag_filename(t)?;
            format!("{t}.json")
        }
        None => newest_state(dir)?,
    };
    let rooted = thegn_core::fsperm::open_private_dir(dir)
        .with_context(|| format!("opening release state directory {}", dir.display()))?;
    let bytes = rooted
        .read_regular(&filename, 1024 * 1024)
        .with_context(|| format!("reading {filename} under {}", dir.display()))?
        .ok_or_else(|| {
            anyhow::Error::new(super::NotFound(format!(
                "release train not found: {filename}"
            )))
        })?;
    let path = dir.join(&filename);
    let text = String::from_utf8(bytes).with_context(|| format!("decoding {}", path.display()))?;
    let state: TrainState =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    if state.schema != train::STATE_SCHEMA {
        bail!(
            "{} has schema {}, expected {}",
            path.display(),
            state.schema,
            train::STATE_SCHEMA
        );
    }
    if state.tag != filename.strip_suffix(".json").unwrap_or_default() {
        bail!(
            "{} contains a different release tag than its filename",
            path.display()
        );
    }
    Ok(state)
}

fn newest_state(dir: &Path) -> Result<String> {
    let entries = std::fs::read_dir(dir).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            anyhow::Error::new(super::NotFound(format!(
                "no release train recorded under {}",
                dir.display()
            )))
        } else {
            anyhow::Error::new(error).context(format!("reading {}", dir.display()))
        }
    })?;
    entries
        .filter_map(|e| e.ok())
        .filter(|e| {
            let path = e.path();
            path.extension().is_some_and(|x| x == "json")
                && e.file_type().is_ok_and(|kind| kind.is_file())
                && path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .is_some_and(|stem| validate_tag_filename(stem).is_ok())
        })
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.file_name())))
        .max()
        .and_then(|(_, name)| name.to_str().map(str::to_string))
        .ok_or_else(|| {
            anyhow::Error::new(super::NotFound(format!(
                "no release train recorded under {}",
                dir.display()
            )))
        })
}

// ---- the train runner ----------------------------------------------------------

struct HostRunner {
    root: PathBuf,
    plan: Option<CutPlan>,
    is_resume: bool,
}

impl HostRunner {
    fn plan(&self) -> Result<&CutPlan> {
        self.plan.as_ref().ok_or_else(|| {
            anyhow!("this stage needs the cut inputs; resume with the original --bump")
        })
    }

    fn branch_tree(&self, branch: &str) -> Result<String> {
        git(&self.root, &["rev-parse", &format!("{branch}^{{tree}}")])
    }
}

impl StageRunner for HostRunner {
    type Error = anyhow::Error;

    fn run(&mut self, stage: Stage, state: &mut TrainState) -> Result<StageOutcome> {
        tracing::info!(target: "thegn::release", %stage, tag = %state.tag, "release train stage");
        let outcome = match stage {
            Stage::Cut => stage_cut_with_resume(&self.root, self.plan()?, self.is_resume),
            Stage::Bump => stage_bump(&self.root, self.plan()?),
            Stage::Changelog => {
                let outcome = stage_changelog(&self.root, self.plan()?)?;
                state.tree = Some(self.branch_tree(&state.branch)?);
                state.branch_sha = Some(git(&self.root, &["rev-parse", &state.branch])?);
                Ok(outcome)
            }
            Stage::Gate => bail!(
                "stage gate is not available in this slice; candidate {} is recorded at {}; \
                 target {} and remote {} were left untouched",
                state.tag,
                state.branch,
                state.target,
                state.remote
            ),
            s => bail!("stage {s} is not available in this slice"),
        }?;
        if stage == Stage::Cut {
            state.main_at_cut = Some(self.plan()?.base_sha.clone());
        }
        Ok(outcome)
    }
}

/// `thegn release train`.
pub fn train(args: TrainArgs, config: &thegn_core::config::ReleaseConfig) -> Result<()> {
    run_train_with_config(&release_root()?, &default_state_dir(), args, config)
}

#[cfg(test)]
fn run_train(root: &Path, state_dir: &Path, args: TrainArgs) -> Result<()> {
    run_train_with_config(
        root,
        state_dir,
        args,
        &thegn_core::config::ReleaseConfig::default(),
    )
}

fn run_train_with_config(
    root: &Path,
    state_dir: &Path,
    args: TrainArgs,
    config: &thegn_core::config::ReleaseConfig,
) -> Result<()> {
    let tag_pattern = args
        .tag_pattern
        .clone()
        .unwrap_or_else(|| config.tag_pattern.clone());
    let mut _writer_guard = None;
    let is_resume = args.resume.is_some();
    let (mut state, plan) = match (&args.resume, args.bump) {
        (Some(tag), _) => {
            let selected = match tag.as_deref() {
                Some(selected) => selected.to_string(),
                None => newest_state(state_dir)?
                    .strip_suffix(".json")
                    .ok_or_else(|| anyhow!("invalid release state filename"))?
                    .to_string(),
            };
            if !args.dry_run {
                _writer_guard = Some(acquire_writer_guard(state_dir, &selected)?);
            }
            let mut state = load_state(state_dir, Some(&selected))?;
            let identity = repository_identity(root)?;
            if state.repository.as_deref() != Some(identity.as_str()) {
                bail!(
                    "release train {} belongs to a different Git repository",
                    state.tag
                );
            }
            state.publish |= args.publish || config.publish;
            state.tap |= args.tap;
            (state, None)
        }
        (None, Some(bump)) => {
            let plan = CutPlan::compute(
                root,
                bump.into(),
                &args.from,
                args.merges.clone(),
                None,
                args.date.clone(),
                args.notes.as_deref(),
            )?;
            let tag = format!("v{}", plan.new);
            train::check_tag_allowed(&tag, &tag_pattern)?;
            if !args.dry_run {
                _writer_guard = Some(acquire_writer_guard(state_dir, &tag)?);
            }
            if state_path(state_dir, &tag).exists() {
                bail!("a train for {tag} is already recorded; use --resume {tag}");
            }
            let mut state = TrainState::new(&tag, &plan.new.to_string(), &plan.branch, &plan.from);
            state.merges = plan.merges.clone();
            state.merge_shas = plan.merge_shas.clone();
            state.base_sha = Some(plan.base_sha.clone());
            state.old_version = Some(plan.old.to_string());
            state.cut_date = Some(plan.date.clone());
            state.notes = plan.notes.clone();
            state.repository = Some(repository_identity(root)?);
            state.publish = args.publish || config.publish;
            state.tap = args.tap;
            (state, Some(plan))
        }
        (None, None) => bail!("pass --bump for a new train or --resume [TAG]"),
    };
    train::check_tag_allowed(&state.tag, &tag_pattern)?;
    // A resumed train rebuilds the cut inputs when its first stages are still
    // open, from what the state file recorded.
    let plan =
        match plan {
            Some(p) => Some(p),
            None if !state.is_complete(Stage::Changelog) => {
                let new = Version::parse(&state.version)?;
                let old =
                    Version::parse(state.old_version.as_deref().ok_or_else(|| {
                        anyhow!("saved release train has no pinned old version")
                    })?)?;
                Some(CutPlan {
                    from: state.from.clone(),
                    base_sha: state
                        .base_sha
                        .clone()
                        .ok_or_else(|| anyhow!("saved release train has no pinned base commit"))?,
                    merges: state.merges.clone(),
                    merge_shas: state.merge_shas.clone(),
                    branch: state.branch.clone(),
                    old,
                    new,
                    date: state
                        .cut_date
                        .clone()
                        .ok_or_else(|| anyhow!("saved release train has no pinned cut date"))?,
                    notes: state.notes.clone(),
                })
            }
            None => None,
        };
    if args.dry_run {
        outln!("release train (dry run): {}", state.tag);
        for s in Stage::ALL {
            let mark = if state.is_complete(s) {
                "done"
            } else if (s.needs_publish() && !state.publish) || (s == Stage::Tap && !state.tap) {
                "skip"
            } else {
                "todo"
            };
            outln!("  {mark:<4} {s}");
        }
        outln!("next: {}", state.next_action());
        return Ok(());
    }
    save_state(state_dir, &state)?;
    let mut runner = HostRunner {
        root: root.to_path_buf(),
        plan,
        is_resume,
    };
    let result = train::drive(
        &mut state,
        &mut runner,
        &mut |s| save_state(state_dir, s),
        &now,
    );
    // Persist whatever a failing stage learned (for example a recorded gate).
    save_state(state_dir, &state)?;
    match result {
        Ok(()) => {
            outln!("{}", state.status_text().trim_end());
            Ok(())
        }
        Err(e) => {
            let stage = state.next_stage().map_or("done", Stage::as_str);
            Err(e.context(format!(
                "release train stopped at stage {stage}; next: {}",
                state.next_action()
            )))
        }
    }
}

/// `thegn release status`.
pub fn status(args: StatusArgs) -> Result<()> {
    let state = load_state(&default_state_dir(), args.tag.as_deref())?;
    if args.json {
        super::emit_json(&state.status_json())?;
    } else {
        outln!("{}", state.status_text().trim_end());
    }
    Ok(())
}

#[cfg_attr(not(test), allow(dead_code))] // `release status` wiring is a later THE-2968 sub-lane.
fn render_status(state: &TrainState, json: bool) -> String {
    if json {
        state.status_json().to_string()
    } else {
        state.status_text().trim_end().to_string()
    }
}

#[cfg(test)]
#[path = "release_train_tests.rs"]
mod tests;
