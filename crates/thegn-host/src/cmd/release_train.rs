//! `thegn release cut`, `thegn release train` and `thegn release status`.
//!
//! The train takes a bump from cut to a landed, pushed and tagged release as
//! one resumable command. Each stage re-reads git before acting (is the branch
//! already cut, is the tag already there, is the remote already at the tip)
//! and the per-release state file (`<state>/thegn/release-train/<tag>.json`,
//! written atomically) records progress so `--resume` continues at the first
//! unfinished stage. The decisions themselves live in
//! [`thegn_core::release_train`]; this module only gathers facts and runs git.
//!
//! Not automated yet: the gate stage records an operator gate result bound to
//! the branch tree (`--gate-passed <TREE>`) until the remote job runner can run
//! a gate against an exact tree, and the build-admission, publish, verify and
//! tap stages stop with a clear message when requested.

use anyhow::{Context, Result, anyhow, bail};
use std::path::{Path, PathBuf};
use std::process::Command;
use thegn_core::outln;
use thegn_core::release_bump::{
    BumpKind, BumpPlan, Version, bump_cargo_lock, bump_cargo_toml, bump_changelog, bump_readme,
    workspace_version,
};
use thegn_core::release_train::{
    self as train, DEFAULT_TAG_PATTERN, GateResult, LandAction, LandFacts, RetryPolicy,
    SSH_KEEPALIVE_COMMAND, Stage, StageOutcome, StageRunner, TagAction, TrainError, TrainState,
};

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
    /// Build host that runs the gate (named in the gate instructions).
    #[arg(long, value_name = "HOST")]
    pub gate: Option<String>,
    /// Record a passing gate for this tree hash. It must equal the release
    /// branch's tree, so a stale gate result never lands.
    #[arg(long, value_name = "TREE")]
    pub gate_passed: Option<String>,
    /// Allowed release tags (default: alpha tags only).
    #[arg(long, value_name = "REGEX")]
    pub tag_pattern: Option<String>,
    /// `core.hooksPath` for the push (hooks that relay to the build host).
    #[arg(long, value_name = "DIR")]
    pub push_hooks_path: Option<PathBuf>,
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

/// A git invocation with its environment adjustments, so tests can snapshot
/// the exact argv and environment without running it.
struct GitCall {
    args: Vec<String>,
    remove_env: Vec<String>,
    set_env: Vec<(String, String)>,
}

impl GitCall {
    fn new<S: AsRef<str>>(args: &[S]) -> GitCall {
        GitCall {
            args: args.iter().map(|a| a.as_ref().to_string()).collect(),
            remove_env: Vec::new(),
            set_env: Vec::new(),
        }
    }

    fn command(&self, root: &Path) -> Command {
        let mut cmd = thegn_core::util::git_cmd(root);
        self.apply(&mut cmd);
        cmd
    }

    /// Add this call's arguments and environment changes to `cmd`.
    fn apply(&self, cmd: &mut Command) {
        cmd.args(&self.args);
        for name in &self.remove_env {
            cmd.env_remove(name);
        }
        for (k, v) in &self.set_env {
            cmd.env(k, v);
        }
    }

    /// Run it; stdout (trimmed) on success, stderr plus stdout on failure so
    /// the retry classifier sees everything git said.
    #[expect(
        clippy::disallowed_methods,
        reason = "off-loop CLI path: release git writes and pushes are not bounded reads"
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
    git_ok(root, &["rev-parse", "-q", "--verify", spec]).filter(|s| !s.is_empty())
}

fn show(root: &Path, rev: &str, name: &str) -> Result<String> {
    // `git show` through the helper trims; the rewrites need the exact text,
    // so restore the trailing newline every tracked file here ends with.
    let text = git(root, &["show", &format!("{rev}:{name}")])?;
    Ok(format!("{text}\n"))
}

/// The push for `refspecs`: dev `THEGN_*` overrides removed (relayed pre-push
/// hooks must see the stable environment), an SSH keepalive for the long hook
/// window, and no force path.
fn push_call(
    remote: &str,
    refspecs: &[&str],
    hooks_path: Option<&Path>,
    env_names: impl IntoIterator<Item = String>,
) -> Result<GitCall, TrainError> {
    let hooks = hooks_path.map(|p| p.to_string_lossy().into_owned());
    let mut call = GitCall::new(&train::push_args(remote, refspecs, hooks.as_deref())?);
    call.remove_env = train::push_env_removals(env_names);
    call.set_env.push((
        "GIT_SSH_COMMAND".to_string(),
        SSH_KEEPALIVE_COMMAND.to_string(),
    ));
    Ok(call)
}

fn push_with_retry(root: &Path, call: &GitCall) -> Result<()> {
    train::retry(
        &RetryPolicy::default(),
        &mut |delay| {
            tracing::warn!(target: "thegn::release", ?delay, "network failure during push; retrying");
            std::thread::sleep(delay);
        },
        |_| call.run(root).map(|_| ()),
    )
    .map_err(|e| anyhow!(e))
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
    merges: Vec<String>,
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
        let old = workspace_version(&show(root, from, "Cargo.toml")?)?;
        let new = old.next(kind)?;
        let notes = notes
            .map(|p| std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display())))
            .transpose()?;
        Ok(CutPlan {
            from: from.to_string(),
            merges,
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

/// Cut: the integration branch from `--from` plus each merge line. Done when
/// the branch already exists.
fn stage_cut(root: &Path, plan: &CutPlan) -> Result<StageOutcome> {
    if rev(root, &format!("refs/heads/{}", plan.branch)).is_some() {
        return Ok(StageOutcome::Done);
    }
    require_clean(root)?;
    git(root, &["switch", "-c", &plan.branch, &plan.from])
        .with_context(|| format!("creating {}", plan.branch))?;
    for line in &plan.merges {
        if let Err(e) = git(root, &["merge", "--no-ff", "--no-edit", line]) {
            // Leave nothing half-cut: the next run starts the cut again.
            for undo in [
                &["merge", "--abort"][..],
                &["switch", "--detach", &plan.from],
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
    checkout(root, &plan.branch)?;
    let bump = BumpPlan {
        old: plan.old.clone(),
        new: plan.new.clone(),
        today: plan.date.clone(),
    };
    let read =
        |n: &str| std::fs::read_to_string(root.join(n)).with_context(|| format!("reading {n}"));
    let outputs = [
        bump_cargo_toml(&read("Cargo.toml")?, &bump)?,
        bump_cargo_lock(&read("Cargo.lock")?, &bump)?,
        bump_readme(&read("README.md")?, &bump)?,
        bump_changelog(&read("CHANGELOG.md")?, &plan.old, &plan.new, &plan.date)?,
    ];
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
    let has_entries = section_has_entries(&show(root, &plan.branch, "CHANGELOG.md")?, &version)?;
    if !has_entries {
        let Some(notes) = &plan.notes else {
            bail!(
                "CHANGELOG.md has no entries under `## [{version}]`; add them or pass --notes FILE"
            );
        };
        checkout(root, &plan.branch)?;
        let text =
            std::fs::read_to_string(root.join("CHANGELOG.md")).context("reading CHANGELOG.md")?;
        let spliced = train::splice_notes(&text, &version, notes).map_err(|e| anyhow!(e))?;
        std::fs::write(root.join("CHANGELOG.md"), spliced).context("writing CHANGELOG.md")?;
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
            "nothing was tagged or pushed; next: thegn release train --resume or gate the branch"
        );
    }
    Ok(())
}

fn release_root() -> Result<PathBuf> {
    let cwd = std::env::current_dir().context("reading the current directory")?;
    thegn_core::util::git_out_path(&cwd, &["rev-parse", "--show-toplevel"])
        .map_err(|e| anyhow!("not inside a git worktree: {e}"))
}

// ---- state file -------------------------------------------------------------

fn default_state_dir() -> PathBuf {
    thegn_core::util::xdg_state_home().join("thegn/release-train")
}

fn state_path(dir: &Path, tag: &str) -> PathBuf {
    dir.join(format!("{tag}.json"))
}

fn save_state(dir: &Path, state: &TrainState) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let bytes = serde_json::to_vec_pretty(state)?;
    let path = state_path(dir, &state.tag);
    thegn_core::fsperm::write_owner_only_atomic(&path, &bytes)
        .with_context(|| format!("writing {}", path.display()))
}

fn load_state(dir: &Path, tag: Option<&str>) -> Result<TrainState> {
    let path = match tag {
        Some(t) => state_path(dir, t),
        None => newest_state(dir)?,
    };
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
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
    Ok(state)
}

fn newest_state(dir: &Path) -> Result<PathBuf> {
    let entries = std::fs::read_dir(dir)
        .with_context(|| format!("no release train recorded under {}", dir.display()))?;
    entries
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .max()
        .map(|(_, p)| p)
        .ok_or_else(|| anyhow!("no release train recorded under {}", dir.display()))
}

// ---- the train runner ----------------------------------------------------------

struct HostRunner {
    root: PathBuf,
    plan: Option<CutPlan>,
    tag_pattern: String,
    gate_passed: Option<String>,
    gate_host: Option<String>,
    hooks_path: Option<PathBuf>,
    state_dir: PathBuf,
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

    fn target_sha(&self, state: &TrainState) -> Result<String> {
        rev(&self.root, &format!("refs/heads/{}", state.target))
            .ok_or_else(|| anyhow!("no local branch {}", state.target))
    }

    fn remote_ref(&self, state: &TrainState, refname: &str) -> Result<Option<String>> {
        let out = train::retry(
            &RetryPolicy::default(),
            &mut std::thread::sleep,
            |_| GitCall::new(&["ls-remote", &state.remote, refname]).run(&self.root),
        )
        .map_err(|e| anyhow!(e))?;
        Ok(out
            .lines()
            .find(|l| l.ends_with(refname))
            .and_then(|l| l.split_whitespace().next())
            .map(str::to_string))
    }

    fn gate(&mut self, state: &mut TrainState) -> Result<StageOutcome> {
        let tree = self.branch_tree(&state.branch)?;
        let branch = git(&self.root, &["rev-parse", &state.branch])?;
        if let Some(g) = &state.gate
            && g.passed
            && g.tree == tree
            && g.branch == branch
        {
            return Ok(StageOutcome::Done);
        }
        let Some(passed) = self.gate_passed.take() else {
            let host = self.gate_host.as_deref().unwrap_or("<build host>");
            bail!(
                "gate: run the gate on {host} against tree {tree} (branch {}), then record it with \
                 `thegn release train --resume {} --gate-passed {tree}`; land never gates locally",
                state.branch,
                state.tag
            );
        };
        if passed != tree {
            return Err(TrainError::TreeMismatch {
                gated: passed,
                branch: tree,
            }
            .into());
        }
        state.gate = Some(GateResult {
            tree: tree.clone(),
            main: self.target_sha(state)?,
            branch: branch.clone(),
            passed: true,
            source: "operator".to_string(),
        });
        state.tree = Some(tree);
        state.branch_sha = Some(branch);
        Ok(StageOutcome::Done)
    }

    fn land(&self, state: &mut TrainState) -> Result<StageOutcome> {
        let branch_now = git(&self.root, &["rev-parse", &state.branch])?;
        let branch_tree = self.branch_tree(&state.branch)?;
        let main_now = self.target_sha(state)?;
        let main_is_ancestor = git_ok(
            &self.root,
            &["merge-base", "--is-ancestor", &main_now, &branch_now],
        )
        .is_some();
        let facts = LandFacts {
            branch_tree: &branch_tree,
            branch_now: &branch_now,
            main_now: &main_now,
            main_is_ancestor,
        };
        match train::check_land(state.gate.as_ref(), facts)? {
            LandAction::AlreadyLanded => {}
            LandAction::FastForward { from, to } => {
                let target = format!("refs/heads/{}", state.target);
                git(
                    &self.root,
                    &[
                        "update-ref",
                        "-m",
                        &format!("release train: land {}", state.tag),
                        &target,
                        &to,
                        &from,
                    ],
                )
                .context("compare-and-swap of the target branch failed; re-run to re-check")?;
                for r in
                    thegn_core::util::resync_branch_checkouts(&self.root, &state.target, &from, &to)
                {
                    tracing::info!(target: "thegn::release", ?r, "target checkout resync");
                }
            }
        }
        Ok(StageOutcome::Done)
    }

    fn push(&self, state: &mut TrainState) -> Result<StageOutcome> {
        let local = self.target_sha(state)?;
        let target = format!("refs/heads/{}", state.target);
        if self.remote_ref(state, &target)?.as_deref() == Some(local.as_str()) {
            return Ok(StageOutcome::Done);
        }
        let spec = format!("{target}:{target}");
        let call = push_call(
            &state.remote,
            &[&spec],
            self.hooks_path.as_deref(),
            std::env::vars_os().map(|(k, _)| k.to_string_lossy().into_owned()),
        )?;
        push_with_retry(&self.root, &call)?;
        Ok(StageOutcome::Done)
    }

    fn tag(&self, state: &mut TrainState) -> Result<StageOutcome> {
        train::check_tag_allowed(&state.tag, &self.tag_pattern)?;
        let wanted = self.target_sha(state)?;
        if state.branch_sha.as_deref().is_some_and(|b| b != wanted) {
            bail!(
                "{} is at {wanted}, not the landed release commit; refusing to tag",
                state.target
            );
        }
        let refname = format!("refs/tags/{}", state.tag);
        let local = rev(&self.root, &format!("{refname}^{{commit}}"));
        if train::tag_action(&state.tag, local.as_deref(), &wanted)? == TagAction::Create {
            git(
                &self.root,
                &[
                    "tag",
                    "-a",
                    &state.tag,
                    "-m",
                    &format!("thegn {}", state.tag),
                    &wanted,
                ],
            )?;
        }
        let peeled = format!("{refname}^{{}}");
        let remote = match self.remote_ref(state, &peeled)? {
            Some(sha) => Some(sha),
            None => self.remote_ref(state, &refname)?,
        };
        if train::tag_action(&state.tag, remote.as_deref(), &wanted)? == TagAction::Create {
            let spec = format!("{refname}:{refname}");
            let call = push_call(
                &state.remote,
                &[&spec],
                self.hooks_path.as_deref(),
                std::env::vars_os().map(|(k, _)| k.to_string_lossy().into_owned()),
            )?;
            push_with_retry(&self.root, &call)?;
        }
        Ok(StageOutcome::Done)
    }

    fn notes(&self, state: &mut TrainState) -> Result<StageOutcome> {
        let changelog = show(&self.root, &state.tag, "CHANGELOG.md")?;
        let last = last_published(&self.root, &changelog, &state.version);
        let body = train::merge_notes(&changelog, last.as_deref());
        std::fs::create_dir_all(&self.state_dir)?;
        let path = self.state_dir.join(format!("{}.notes.md", state.tag));
        thegn_core::fsperm::write_owner_only_atomic(&path, body.as_bytes())
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(StageOutcome::Done)
    }
}

/// The newest changelog version below `version` that has a local tag.
fn last_published(root: &Path, changelog: &str, version: &str) -> Option<String> {
    changelog
        .lines()
        .filter_map(|l| l.strip_prefix("## [")?.split(']').next())
        .filter(|v| *v != "Unreleased" && *v != version)
        .find(|v| rev(root, &format!("refs/tags/v{v}")).is_some())
        .map(str::to_string)
}

impl StageRunner for HostRunner {
    type Error = anyhow::Error;

    fn run(&mut self, stage: Stage, state: &mut TrainState) -> Result<StageOutcome> {
        tracing::info!(target: "thegn::release", %stage, tag = %state.tag, "release train stage");
        let outcome = match stage {
            Stage::Cut => stage_cut(&self.root, self.plan()?),
            Stage::Bump => stage_bump(&self.root, self.plan()?),
            Stage::Changelog => {
                let outcome = stage_changelog(&self.root, self.plan()?)?;
                state.tree = Some(self.branch_tree(&state.branch)?);
                state.branch_sha = Some(git(&self.root, &["rev-parse", &state.branch])?);
                Ok(outcome)
            }
            Stage::Gate => self.gate(state),
            Stage::Land => self.land(state),
            Stage::Push => self.push(state),
            Stage::Tag => self.tag(state),
            Stage::Notes => self.notes(state),
            s if s.needs_publish() && !state.publish => Ok(StageOutcome::Skipped),
            Stage::Tap if !state.tap => Ok(StageOutcome::Skipped),
            s => bail!(
                "stage {s} is not automated yet; finish it by hand (see RELEASING.md), \
                 then resume without --publish/--tap"
            ),
        }?;
        if stage == Stage::Cut {
            state.main_at_cut = Some(git(&self.root, &["rev-parse", &self.plan()?.from])?);
        }
        Ok(outcome)
    }
}

/// `thegn release train`.
pub fn train(args: TrainArgs) -> Result<()> {
    run_train(&release_root()?, &default_state_dir(), args)
}

fn run_train(root: &Path, state_dir: &Path, args: TrainArgs) -> Result<()> {
    let tag_pattern = args
        .tag_pattern
        .clone()
        .unwrap_or_else(|| DEFAULT_TAG_PATTERN.to_string());
    let (mut state, plan) = match (&args.resume, args.bump) {
        (Some(tag), _) => {
            let mut state = load_state(state_dir, tag.as_deref())?;
            state.publish |= args.publish;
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
            if state_path(state_dir, &tag).exists() {
                bail!("a train for {tag} is already recorded; use --resume {tag}");
            }
            let mut state = TrainState::new(&tag, &plan.new.to_string(), &plan.branch, &plan.from);
            state.merges = plan.merges.clone();
            state.publish = args.publish;
            state.tap = args.tap;
            (state, Some(plan))
        }
        (None, None) => bail!("pass --bump for a new train or --resume [TAG]"),
    };
    train::check_tag_allowed(&state.tag, &tag_pattern)?;
    // A resumed train rebuilds the cut inputs when its first stages are still
    // open, from what the state file recorded.
    let plan = match plan {
        Some(p) => Some(p),
        None if !state.is_complete(Stage::Changelog) => {
            let new = Version::parse(&state.version)?;
            let old = workspace_version(&show(root, &state.from, "Cargo.toml")?)?;
            Some(CutPlan {
                from: state.from.clone(),
                merges: state.merges.clone(),
                branch: state.branch.clone(),
                old,
                new,
                date: resolve_date(args.date.clone())?,
                notes: args
                    .notes
                    .as_deref()
                    .map(std::fs::read_to_string)
                    .transpose()?,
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
        tag_pattern,
        gate_passed: args.gate_passed,
        gate_host: args.gate,
        hooks_path: args.push_hooks_path,
        state_dir: state_dir.to_path_buf(),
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
    outln!("{}", render_status(&state, args.json));
    Ok(())
}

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
