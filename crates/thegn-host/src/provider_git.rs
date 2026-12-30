//! Credential-free git transport for provider sandboxes (THE-2021).
//!
//! **In:** provisioning seeds the sandbox repository from a host-side
//! `git bundle` of the worktree's branch, uploaded over the provider files API
//! (`seed_from_bundle`, the plan's `bundle_seed` step). The sandbox needs no
//! ssh key or token to get the code, and no vendor CLI is involved.
//!
//! **Back:** `thegn env pull` (`pull_back`) bundles the commits made inside
//! the sandbox, downloads the bundle, fetches it into a scratch ref
//! (`refs/thegn/pull/<worktree>`) and fast-forwards the lane's own branch when
//! that is safe. Anything else (a diverged sandbox branch, a dirty local
//! checkout) stays in the scratch ref for the user to merge; pull-back never
//! writes any other branch and never forces.
//!
//! Script text lives in [`thegn_core::syncstate`] (pure, unit-tested). Every
//! function here blocks on provider calls and git, so it runs only on the CLI
//! or the off-loop provisioning path.

use std::ffi::OsStr;
use std::path::Path;

use anyhow::Context;
use thegn_core::config::{Config, SandboxGitConfig, SandboxGitMode};
use thegn_core::config_sandbox::git_policy;
use thegn_core::syncstate;
use thegn_svc::provider::Provider;

use crate::agent::block_on_provider;

/// Largest repository bundle the seed step uploads.
pub(crate) const MAX_SEED_BUNDLE_BYTES: u64 = 512 * 1024 * 1024;

/// Largest sandbox bundle `env pull` downloads.
pub(crate) const MAX_PULL_BUNDLE_BYTES: u64 = 512 * 1024 * 1024;

/// Scratch-ref namespace pull-back fetches into (never a branch).
pub(crate) const PULL_REF_PREFIX: &str = "refs/thegn/pull/";

const MIB: u64 = 1024 * 1024;

/// The seed-cap refusal.
pub(crate) fn seed_cap_message(bytes: u64) -> String {
    format!(
        "the repository bundle is {} MiB, over the {} MiB seed cap; set `[sandbox.git] transport = \"clone\"` (and a credential) for this env",
        bytes.div_ceil(MIB),
        MAX_SEED_BUNDLE_BYTES / MIB
    )
}

/// The open-path refusal when the sandbox repository is not provisioned and
/// nothing can run a command in the sandbox (THE-2014).
pub(crate) fn no_exec_channel_message(cli: &str) -> String {
    format!(
        "the sandbox repository is not provisioned and no provider exec channel is available (the `{cli}` CLI is not on PATH); run `thegn env up` first"
    )
}

/// What one `thegn env pull` did to the local branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PullOutcome {
    /// The sandbox has nothing the local branch lacks.
    UpToDate,
    /// The local branch (and its checkout) moved forward to the sandbox head.
    FastForwarded {
        from: String,
        to: String,
        commits: u64,
    },
    /// The sandbox head is not a descendant of the local tip; it is kept in
    /// `kept_ref` for the user to merge.
    Diverged { kept_ref: String, vm_head: String },
    /// A fast-forward was possible but the local checkout has uncommitted
    /// tracked changes; the sandbox head is kept in `kept_ref`.
    LocalDirty { kept_ref: String },
}

impl PullOutcome {
    fn label(&self) -> &'static str {
        match self {
            PullOutcome::UpToDate => "up_to_date",
            PullOutcome::FastForwarded { .. } => "fast_forwarded",
            PullOutcome::Diverged { .. } => "diverged",
            PullOutcome::LocalDirty { .. } => "local_dirty",
        }
    }
}

/// A `PullOutcome` with the branch it applies to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PullReport {
    pub branch: String,
    pub outcome: PullOutcome,
    /// `push-lane` only: what happened to the push of the fast-forwarded
    /// branch to `origin` (`None` when no push was due).
    pub push: Option<String>,
}

pub(crate) type CountedPull = (PullReport, Option<u64>);

fn short(oid: &str) -> &str {
    oid.get(..12).unwrap_or(oid)
}

impl PullReport {
    /// The one-line CLI summary.
    pub(crate) fn summary(&self) -> String {
        match &self.push {
            Some(push) => format!("{}; {push}", self.outcome_summary()),
            None => self.outcome_summary(),
        }
    }

    fn outcome_summary(&self) -> String {
        let branch = &self.branch;
        match &self.outcome {
            PullOutcome::UpToDate => "up to date".to_string(),
            PullOutcome::FastForwarded { from, to, commits } => format!(
                "fast-forwarded {branch} {}..{} ({commits} commit{})",
                short(from),
                short(to),
                if *commits == 1 { "" } else { "s" }
            ),
            PullOutcome::Diverged { kept_ref, vm_head } => format!(
                "kept {kept_ref}: the sandbox head {} is not a descendant of {branch}; merge it yourself",
                short(vm_head)
            ),
            PullOutcome::LocalDirty { kept_ref } => format!(
                "kept {kept_ref}: {branch} has uncommitted changes in the worktree; merge it yourself"
            ),
        }
    }
}

/// Decide what to do with a fetched sandbox head. Pure.
pub(crate) fn classify_pull(
    local_tip: &str,
    fetched_head: &str,
    is_ancestor: bool,
    clean: bool,
    kept_ref: &str,
    commits: u64,
) -> PullOutcome {
    if local_tip == fetched_head {
        PullOutcome::UpToDate
    } else if !is_ancestor {
        PullOutcome::Diverged {
            kept_ref: kept_ref.to_string(),
            vm_head: fetched_head.to_string(),
        }
    } else if !clean {
        PullOutcome::LocalDirty {
            kept_ref: kept_ref.to_string(),
        }
    } else {
        PullOutcome::FastForwarded {
            from: local_tip.to_string(),
            to: fetched_head.to_string(),
            commits,
        }
    }
}

/// Branches a sandbox pull-back never writes: `main`, the repository's
/// default branch and the configured merge target.
pub(crate) fn is_protected_branch(
    branch: &str,
    default_branch: Option<&str>,
    merge_target: &str,
) -> bool {
    let branch = short_branch(branch);
    let target = short_branch(merge_target);
    branch == "main"
        || default_branch.is_some_and(|d| {
            let d = short_branch(d);
            d != "HEAD" && d == branch
        })
        || (!target.is_empty() && target != "auto" && target == branch)
}

/// A branch name with surrounding whitespace and a leading `refs/heads/`
/// removed, so `refs/heads/x` and `x` compare equal.
fn short_branch(name: &str) -> &str {
    let name = name.trim();
    name.strip_prefix("refs/heads/").unwrap_or(name)
}

/// Gate a pull-back into `branch`. Fails closed when the default branch is
/// unknown: a read failure, or the `HEAD` fallback
/// [`thegn_core::worktree::default_branch_checked`] returns when neither
/// `origin/HEAD` nor `main`/`master` exists. Pure.
pub(crate) fn check_pull_target(
    branch: &str,
    default_branch: Result<&str, &str>,
    merge_target: &str,
) -> Result<(), String> {
    let default_branch = match default_branch {
        Ok(d) if short_branch(d) != "HEAD" && !short_branch(d).is_empty() => d,
        Ok(_) => {
            return Err(format!(
                "refusing to pull sandbox commits into {branch}: the repository's default branch is unknown; set origin/HEAD (`git remote set-head origin --auto`) or `merge_queue.target_branch`"
            ));
        }
        Err(error) => {
            return Err(format!(
                "refusing to pull sandbox commits into {branch}: the repository's default branch could not be read ({error}); set origin/HEAD (`git remote set-head origin --auto`) or `merge_queue.target_branch`"
            ));
        }
    };
    if is_protected_branch(branch, Some(default_branch), merge_target) {
        return Err(format!(
            "refusing to pull sandbox commits into {branch}: it is the repository's default branch or merge target, which a sandbox never writes; check out the lane branch first"
        ));
    }
    Ok(())
}

/// The merge target as the `[sandbox.git]` policy checks see it: `auto` (or
/// blank) is the default branch, `None` when that is unknown too.
fn policy_target<'a>(merge_target: &'a str, default_branch: Option<&'a str>) -> Option<&'a str> {
    let target = merge_target.trim();
    if target.is_empty() || target == "auto" {
        default_branch
    } else {
        Some(target)
    }
}

/// The `[sandbox.git]` gate on a pull-back into `branch` (THE-2021): a
/// `read-only` sandbox has nothing to pull, and the ref must pass
/// [`git_policy::check_pull_ref`] (merge target, default branch, `deny_refs`).
/// `default_branch` is `None` when unknown; `ignore_case` is the worktree's
/// `core.ignorecase` (see `git_ignore_case`). Pure.
pub(crate) fn check_pull_policy(
    git: &SandboxGitConfig,
    branch: &str,
    default_branch: Option<&str>,
    merge_target: &str,
    ignore_case: bool,
) -> Result<(), String> {
    if git.mode == SandboxGitMode::ReadOnly {
        return Err("mode = read-only: the sandbox cannot produce commits to pull".to_string());
    }
    git_policy::check_pull_ref(
        git,
        &format!("refs/heads/{}", short_branch(branch)),
        policy_target(merge_target, default_branch),
        default_branch,
        ignore_case,
    )
}

/// Should a pull-back that fast-forwarded `branch` push it to `origin`?
/// `None` outside `push-lane`; otherwise [`git_policy::check_push_ref`]'s
/// verdict (`push_refs` match, never the merge target / default branch /
/// `deny_refs`). Pure.
pub(crate) fn push_decision(
    git: &SandboxGitConfig,
    branch: &str,
    default_branch: Option<&str>,
    merge_target: &str,
    ignore_case: bool,
) -> Option<Result<(), String>> {
    (git.mode == SandboxGitMode::PushLane).then(|| {
        git_policy::check_push_ref(
            git,
            &format!("refs/heads/{}", short_branch(branch)),
            policy_target(merge_target, default_branch),
            default_branch,
            ignore_case,
        )
    })
}

/// The worktree's `core.ignorecase`: on a case-insensitive filesystem the
/// loose refs `refs/heads/MAIN` and `refs/heads/main` are one file, so the
/// `[sandbox.git]` ref checks must compare case-insensitively (THE-3355).
/// An unset setting is `false`; a failed read refuses pull-back.
fn git_ignore_case(worktree: &Path) -> anyhow::Result<bool> {
    git_ignore_case_with(|| {
        thegn_core::util::git_out_result(worktree, &["config", "--bool", "core.ignorecase"])
    })
}

fn git_ignore_case_with(
    read: impl FnOnce() -> Result<String, thegn_core::git_run::GitOutcome>,
) -> anyhow::Result<bool> {
    match read() {
        Ok(value) if value == "true" => Ok(true),
        Ok(value) if value == "false" => Ok(false),
        Ok(value) => anyhow::bail!("unexpected core.ignorecase value {value:?}"),
        Err(thegn_core::git_run::GitOutcome::Exit { code: Some(1), .. }) => Ok(false),
        Err(error) => Err(anyhow::anyhow!("could not read core.ignorecase: {error}")),
    }
}

/// The worktree env's effective `[sandbox.git]`: the global table with the
/// `[env.<name>.sandbox.git]` overlay applied.
fn env_git_policy(cfg: &Config, env_name: &str) -> SandboxGitConfig {
    match cfg
        .env
        .get(env_name)
        .and_then(|env| env.sandbox.git.as_ref())
    {
        Some(overlay) => cfg.sandbox.git.merged(overlay),
        None => cfg.sandbox.git.clone(),
    }
}

/// `git push origin refs/heads/<branch>:refs/heads/<branch>` from the host
/// (`push-lane`, after a fast-forward); the one-line result for the report.
fn push_lane_branch(worktree: &Path, branch: &str) -> String {
    let refspec = format!("refs/heads/{branch}:refs/heads/{branch}");
    match git_write(
        worktree,
        ["push", "--porcelain", "origin", refspec.as_str()],
        &format!("git push origin {branch}"),
    ) {
        Ok(_) => format!("pushed {branch} to origin"),
        Err(error) => format!("push of {branch} to origin failed: {error:#}"),
    }
}

/// The scratch ref a worktree's pull-back fetches into: the worktree's
/// directory name reduced to `[A-Za-z0-9_-]` plus a short hash of the full
/// worktree path (so it is always a valid, single-component ref name, and
/// two worktrees sharing a directory name never share a scratch ref).
pub(crate) fn pull_ref_for(worktree: &Path) -> String {
    use sha2::{Digest, Sha256};
    let base = worktree
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mapped: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let key = mapped.trim_matches('-');
    let key = if key.is_empty() { "worktree" } else { key };
    let digest = Sha256::digest(worktree.as_os_str().as_encoded_bytes());
    let hash: String = digest[..4].iter().map(|b| format!("{b:02x}")).collect();
    format!("{PULL_REF_PREFIX}{key}-{hash}")
}

/// Run a mutating git command in `dir`, failing with its stderr tail.
#[expect(
    clippy::disallowed_methods,
    reason = "off-loop CLI/provisioning path: git writes are not bounded reads"
)]
fn git_write<I, S>(dir: &Path, args: I, what: &str) -> anyhow::Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let out = thegn_core::util::git_cmd(dir)
        .args(args)
        .output()
        .with_context(|| format!("{what}: could not run git"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!(
            "{what} failed ({}): {}",
            out.status,
            crate::provision_recover::stderr_gist(&stderr)
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// `git <args>` read on the bounded policy, with a readable error.
fn git_read(dir: &Path, args: &[&str]) -> anyhow::Result<String> {
    thegn_core::util::git_out_result(dir, args)
        .map_err(|e| anyhow::anyhow!("git {} in {}: {e}", args.join(" "), dir.display()))
}

/// The commit `refs/heads/<branch>` points at in `worktree`.
fn branch_tip(worktree: &Path, branch: &str) -> anyhow::Result<String> {
    let spec = format!("refs/heads/{branch}^{{commit}}");
    let tip = git_read(worktree, &["rev-parse", "--verify", "-q", &spec])?;
    anyhow::ensure!(!tip.is_empty(), "branch {branch} has no commit");
    Ok(tip)
}

fn check_branch_name(worktree: &Path, branch: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !branch.is_empty() && !branch.starts_with('-'),
        "refusing to bundle branch {branch:?}"
    );
    git_read(worktree, &["check-ref-format", "--branch", branch])
        .with_context(|| format!("{branch:?} is not a valid branch name"))?;
    Ok(())
}

/// Bundle `refs/heads/<branch>` of `worktree` into `out`; with `exclude`, a
/// thin bundle of only the commits not reachable from that commit.
fn bundle_branch(
    worktree: &Path,
    branch: &str,
    exclude: Option<&str>,
    out: &Path,
) -> anyhow::Result<()> {
    let refname = format!("refs/heads/{branch}");
    let mut args = vec![
        OsStr::new("bundle"),
        OsStr::new("create"),
        out.as_os_str(),
        OsStr::new(&refname),
    ];
    let exclude = exclude.map(|oid| format!("^{oid}"));
    if let Some(exclude) = &exclude {
        args.push(OsStr::new(exclude));
    }
    git_write(worktree, args, "git bundle create").map(|_| ())
}

/// Write a shallow repository's reachable objects as a fetchable pack. Bundles
/// omit the repository's shallow boundary, so consumers try to read parents
/// that were never present in the source clone. `git pack-objects` streams
/// straight into `out`: the pack is never held in host memory here, so the
/// caller can size it on disk before reading it.
fn shallow_pack(worktree: &Path, tip: &str, out: &Path) -> anyhow::Result<Vec<u8>> {
    use std::io::Write;
    use std::process::Stdio;

    let shallow_path = git_read(worktree, &["rev-parse", "--git-path", "shallow"])?;
    let shallow_path = Path::new(&shallow_path);
    let shallow_path = if shallow_path.is_absolute() {
        shallow_path.to_path_buf()
    } else {
        worktree.join(shallow_path)
    };
    let boundaries = std::fs::read(&shallow_path)
        .with_context(|| format!("read shallow boundary {}", shallow_path.display()))?;
    let pack_file = std::fs::File::create(out)
        .with_context(|| format!("create shallow seed pack {}", out.display()))?;
    let mut child = thegn_core::util::git_cmd(worktree)
        .args(["pack-objects", "--stdout", "--revs", "--shallow"])
        .stdin(Stdio::piped())
        .stdout(Stdio::from(pack_file))
        .stderr(Stdio::piped())
        .spawn()
        .context("git pack-objects: could not run git")?;
    let mut input = child
        .stdin
        .take()
        .context("git pack-objects: missing stdin")?;
    let write_result = input.write_all(format!("{tip}\n").as_bytes());
    drop(input);
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking provider-git path runs off the UI loop; git pack-objects ends when its stdin closes"
    )]
    let output = child
        .wait_with_output()
        .context("git pack-objects: could not wait for git")?;
    write_result.context("git pack-objects: could not provide the branch tip")?;
    if !output.status.success() {
        anyhow::bail!(
            "git pack-objects failed ({}): {}",
            output.status,
            crate::provision_recover::stderr_gist(&String::from_utf8_lossy(&output.stderr))
        );
    }
    Ok(boundaries)
}

/// Write a depth-1 pack of `tip`: the commit and every object of its tree, no
/// history. The caller records `tip` itself as the shallow boundary. A full
/// clone of a large repository bundles to more than a provider's upload limit
/// (THE-3099: ~480 MB for thegn, over Sprites' 256 MiB file write); its tip
/// tree is a few tens of MB. Streams git's output straight into `out`.
fn tip_pack(worktree: &Path, tip: &str, out: &Path) -> anyhow::Result<()> {
    use std::process::Stdio;

    let pack_file = std::fs::File::create(out)
        .with_context(|| format!("create tip seed pack {}", out.display()))?;
    let mut objects = thegn_core::util::git_cmd(worktree)
        .args(["rev-list", "--objects", "-n", "1", tip])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("git rev-list: could not run git")?;
    let listed = objects
        .stdout
        .take()
        .context("git rev-list: missing stdout")?;
    let pack = thegn_core::util::git_cmd(worktree)
        .args(["pack-objects", "--stdout", "-q"])
        .stdin(Stdio::from(listed))
        .stdout(Stdio::from(pack_file))
        .stderr(Stdio::piped())
        .spawn()
        .context("git pack-objects: could not run git")?;
    #[expect(
        clippy::disallowed_methods,
        reason = "blocking provider-git path runs off the UI loop; both git children end when rev-list's output ends"
    )]
    let (listed, packed) = (objects.wait_with_output(), pack.wait_with_output());
    let listed = listed.context("git rev-list: could not wait for git")?;
    let packed = packed.context("git pack-objects: could not wait for git")?;
    if !listed.status.success() {
        anyhow::bail!(
            "git rev-list --objects failed ({}): {}",
            listed.status,
            crate::provision_recover::stderr_gist(&String::from_utf8_lossy(&listed.stderr))
        );
    }
    if !packed.status.success() {
        anyhow::bail!(
            "git pack-objects failed ({}): {}",
            packed.status,
            crate::provision_recover::stderr_gist(&String::from_utf8_lossy(&packed.stderr))
        );
    }
    Ok(())
}

/// An anonymous fetch URL for `origin` that a sandbox can use, or `None`.
/// scp-style and `ssh://` remotes become https (the sandbox has no ssh key);
/// a URL carrying credentials is never forwarded.
fn sandbox_fetch_url(url: &str) -> Option<String> {
    let url = url.trim();
    if let Some(rest) = url.strip_prefix("https://") {
        let authority = rest.split('/').next().unwrap_or("");
        return (!authority.contains('@') && !authority.is_empty()).then(|| url.to_string());
    }
    if url.starts_with("file://") {
        return Some(url.to_string());
    }
    let (host, path) = if let Some(rest) = url.strip_prefix("ssh://") {
        let rest = rest.strip_prefix("git@").unwrap_or(rest);
        let (authority, path) = rest.split_once('/')?;
        (authority.split(':').next()?, path)
    } else {
        let rest = url.strip_prefix("git@")?;
        rest.split_once(':')?
    };
    if host.is_empty() || host.contains('@') || path.is_empty() {
        return None;
    }
    Some(format!("https://{host}/{path}"))
}

/// Where a sandbox can fetch most of `tip` itself: `origin`'s fetch URL and
/// the newest commit of `tip`'s history that `origin` already has.
fn remote_seed_base(worktree: &Path, tip: &str) -> Option<(String, String)> {
    let url = sandbox_fetch_url(&git_read(worktree, &["remote", "get-url", "origin"]).ok()?)?;
    [
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/main",
        "refs/remotes/origin/master",
    ]
    .iter()
    .find_map(|r| {
        git_read(worktree, &["merge-base", tip, r])
            .ok()
            .filter(|base| !base.is_empty())
    })
    .map(|base| (url, base))
}

/// Seed an empty sandbox workdir from the git remote plus a thin bundle: the
/// sandbox fetches `base` at depth 1 from `url` itself, and only the commits
/// `base..tip` cross the host-to-sandbox link (THE-3099: assume that link is
/// slow). Any failure removes the half-built repository so the caller can
/// fall back to uploading the tip. Returns the bytes uploaded.
#[expect(clippy::too_many_arguments, reason = "one seeding step's inputs")]
fn seed_from_remote(
    t: &dyn SeedTransport,
    wt: &Path,
    tmp: &Path,
    workdir: &str,
    branch: &str,
    tip: &str,
    url: &str,
    base: &str,
    cap: u64,
    read_artifact: &mut dyn FnMut(&Path, u64) -> anyhow::Result<Vec<u8>>,
) -> anyhow::Result<usize> {
    let dir = stage_dir_with(t)?;
    let staged = syncstate::staged_artifact_path(&dir, "seed.bundle");
    let mut uploaded = 0;
    if tip != base {
        let bundle = tmp.join("seed.thin.bundle");
        let refname = format!("refs/heads/{branch}");
        let exclude = format!("^{base}");
        git_write(
            wt,
            [
                OsStr::new("bundle"),
                OsStr::new("create"),
                bundle.as_os_str(),
                OsStr::new(&refname),
                OsStr::new(&exclude),
            ],
            "git bundle create (thin)",
        )?;
        let bytes = read_artifact(&bundle, cap)?;
        uploaded = bytes.len();
        if let Err(error) = t
            .write(&staged, &bytes)
            .with_context(|| format!("upload the commits since {base} to {staged}"))
        {
            remove_stage_dir_with(t, &dir);
            return Err(error);
        }
    }
    let q = thegn_core::util::sh_quote;
    let (wd, br, oid) = (q(workdir), q(branch), q(tip));
    let apply = if tip == base {
        String::new()
    } else {
        format!(
            "git -C {wd} fetch -q --no-tags {bundle} {src} 2>&1 || fail bundle_fetch; ",
            bundle = q(&staged),
            src = q(&format!("refs/heads/{branch}:refs/thegn/seed")),
        )
    };
    let script = format!(
        "fail() {{ rm -rf -- {wd}/.git; rm -rf -- {dir}; printf 'TG-SEED-ERROR:%s\\n' \"$1\"; exit 70; }}; \
         mkdir -p -- {wd} || fail workdir; \
         [ -z \"$(ls -A -- {wd} 2>/dev/null)\" ] || fail workdir; \
         git -C {wd} init -q 2>&1 || fail init; \
         git -C {wd} fetch -q --depth=1 --no-tags {url} {base} 2>&1 || fail remote_fetch; \
         {apply}\
         git -C {wd} update-ref refs/heads/{br} {oid} 2>&1 || fail ref; \
         git -C {wd} update-ref -d refs/thegn/seed 2>/dev/null; \
         git -C {wd} checkout -q {br} 2>&1 || fail checkout; \
         [ \"$(git -C {wd} rev-parse HEAD 2>/dev/null)\" = {oid} ] || fail verify; \
         rm -rf -- {dir}; echo 'TG-SEED-OK remote'",
        dir = q(&dir),
        url = q(url),
        base = q(base),
    );
    let (code, out) = t
        .sh(&script)
        .with_context(|| format!("seed {} repository from the git remote", t.label()))?;
    if code != 0 {
        let marker = out
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with("TG-SEED-ERROR:"))
            .unwrap_or("TG-SEED-ERROR:exec");
        anyhow::bail!(
            "seeding {workdir} from {url} failed ({marker}, exit {code}): {}",
            crate::provision_recover::stderr_gist(&out)
        );
    }
    Ok(uploaded)
}

/// What a tip seed finds in the remote workdir before it uploads anything.
#[derive(Debug, PartialEq, Eq)]
enum RemoteRepo {
    /// No repository: a depth-1 seed cannot overwrite commits made there. A
    /// lone `.git` with no commit (a seed killed part way) is cleared to this.
    Empty,
    /// HEAD already contains the tip and the tree is clean: upload nothing.
    Present,
    /// A repository at this HEAD that lacks the tip.
    Head(String),
    /// Anything else (no HEAD beside other files, unreadable output).
    Unknown,
}

/// Probe the remote `workdir` so a re-seed sends only what the sandbox lacks
/// (THE-3099: a full-history bundle can exceed the provider's write cap).
fn probe_remote_repo(
    t: &dyn SeedTransport,
    workdir: &str,
    tip: &str,
) -> anyhow::Result<RemoteRepo> {
    let q = thegn_core::util::sh_quote;
    let (wd, oid) = (q(workdir), q(tip));
    let script = format!(
        "if [ ! -e {wd}/.git ]; then echo TG-SEED-EMPTY; exit 0; fi; \
         h=$(git -C {wd} rev-parse -q --verify 'HEAD^{{commit}}' 2>/dev/null); \
         if [ -z \"$h\" ]; then \
           if [ \"$(ls -A -- {wd})\" = .git ]; then rm -rf -- {wd}/.git && echo TG-SEED-EMPTY; exit 0; fi; \
           echo TG-SEED-REPO; exit 0; \
         fi; \
         if git -C {wd} merge-base --is-ancestor {oid} HEAD 2>/dev/null \
           && git -C {wd} diff-index --quiet HEAD -- 2>/dev/null; then echo TG-SEED-PRESENT; exit 0; fi; \
         echo \"TG-SEED-HEAD $h\""
    );
    let (code, out) = t
        .sh(&script)
        .with_context(|| format!("check for an existing repository in {}", t.label()))?;
    anyhow::ensure!(
        code == 0,
        "checking {workdir} for an existing repository failed (exit {code}): {}",
        crate::provision_recover::stderr_gist(&out)
    );
    Ok(parse_remote_repo(&out))
}

fn parse_remote_repo(out: &str) -> RemoteRepo {
    for line in out.lines().map(str::trim) {
        match line {
            "TG-SEED-EMPTY" => return RemoteRepo::Empty,
            "TG-SEED-PRESENT" => return RemoteRepo::Present,
            _ => {}
        }
        if let Some(oid) = line.strip_prefix("TG-SEED-HEAD ") {
            let oid = oid.trim();
            if !oid.is_empty() && oid.bytes().all(|b| b.is_ascii_hexdigit()) {
                return RemoteRepo::Head(oid.to_string());
            }
        }
    }
    RemoteRepo::Unknown
}

/// Read a local seed artifact (bundle or pack), sizing it on disk first so one
/// over `cap` bytes is refused before any of it is loaded into memory.
fn read_seed_artifact(path: &Path, cap: u64) -> anyhow::Result<Vec<u8>> {
    read_seed_artifact_with(path, cap, |path: &Path| std::fs::read(path))
}

fn read_seed_artifact_with(
    path: &Path,
    cap: u64,
    read: impl FnOnce(&Path) -> std::io::Result<Vec<u8>>,
) -> anyhow::Result<Vec<u8>> {
    let size = std::fs::metadata(path)
        .with_context(|| format!("stat {}", path.display()))?
        .len();
    if size > cap {
        anyhow::bail!(seed_cap_message(size));
    }
    read(path).with_context(|| format!("read {}", path.display()))
}

/// Run one `/bin/sh` script in the sandbox (login PATH, stderr folded).
fn sandbox_sh(
    provider: &Provider,
    id: &str,
    script: &str,
    exec_env: &[(String, String)],
) -> anyhow::Result<(i32, String)> {
    let argv = crate::provision_recover::exec_login_argv(script);
    let to = crate::agent::provision_step_timeout("bundle_seed");
    block_on_provider(|| async {
        match tokio::time::timeout(to, provider.run_exec(id, &argv, None, exec_env)).await {
            Ok(result) => result,
            Err(_) => Err(anyhow::anyhow!("exec timed out after {}s", to.as_secs())),
        }
    })
}

/// Create a private staging directory in the sandbox; returns its path.
fn stage_dir(
    provider: &Provider,
    id: &str,
    exec_env: &[(String, String)],
) -> anyhow::Result<String> {
    stage_dir_with(&ProviderSeed {
        provider,
        id,
        exec_env,
    })
}

fn remove_stage_dir(provider: &Provider, id: &str, dir: &str, exec_env: &[(String, String)]) {
    remove_stage_dir_with(
        &ProviderSeed {
            provider,
            id,
            exec_env,
        },
        dir,
    );
}

/// Remove a staging directory through `t`; a failure is logged, not raised.
fn remove_stage_dir_with(t: &dyn SeedTransport, dir: &str) {
    let script = format!("rm -rf -- {}", thegn_core::util::sh_quote(dir));
    match t.sh(&script) {
        Ok((0, _)) => {}
        Ok((code, out)) => tracing::warn!(
            target: "thegn::git_audit",
            dir,
            code,
            output = %crate::provision_recover::stderr_gist(&out),
            "could not remove the sandbox staging directory"
        ),
        Err(error) => tracing::warn!(
            target: "thegn::git_audit",
            dir,
            error = %format!("{error:#}"),
            "could not remove the sandbox staging directory"
        ),
    }
}

/// How the bundle seed reaches the remote side: run a `/bin/sh` script there
/// (stderr folded into the output) and write a file there. Implemented by a
/// managed provider (`ProviderSeed`) and by a plain ssh host
/// (`crate::ssh_seed::SshSeed`), so both seed through one code path.
pub(crate) trait SeedTransport {
    /// Run `script` remotely; returns `(exit code, combined output)`.
    fn sh(&self, script: &str) -> anyhow::Result<(i32, String)>;
    /// Write `bytes` to the remote `path` (its directory is the staging dir).
    fn write(&self, path: &str, bytes: &[u8]) -> anyhow::Result<()>;
    /// A short name for the remote side, for error messages.
    fn label(&self) -> String;
}

/// `SeedTransport` over a managed provider's exec + files API.
pub(crate) struct ProviderSeed<'a> {
    pub(crate) provider: &'a Provider,
    pub(crate) id: &'a str,
    pub(crate) exec_env: &'a [(String, String)],
}

impl SeedTransport for ProviderSeed<'_> {
    fn sh(&self, script: &str) -> anyhow::Result<(i32, String)> {
        sandbox_sh(self.provider, self.id, script, self.exec_env)
    }

    fn write(&self, path: &str, bytes: &[u8]) -> anyhow::Result<()> {
        block_on_provider(|| async { self.provider.write(self.id, path, bytes).await })
    }

    fn label(&self) -> String {
        "the sandbox".to_string()
    }
}

/// Create a private staging directory through `t`; returns its path.
fn stage_dir_with(t: &dyn SeedTransport) -> anyhow::Result<String> {
    let dir = crate::parity::random_staging_dir()?;
    let (code, out) = t
        .sh(&syncstate::stage_dir_script(&dir))
        .with_context(|| format!("create staging directory {dir} in {}", t.label()))?;
    anyhow::ensure!(
        code == 0,
        "staging directory {dir} could not be created privately (exit {code}): {}",
        crate::provision_recover::stderr_gist(&out)
    );
    Ok(dir)
}

/// Seed the sandbox repository at `workdir` from a bundle of the local
/// `branch` in `worktree` (the plan's `bundle_seed` step). NOT best-effort:
/// any failure fails the step, since without it the sandbox has no repository.
// off-loop: provisioning path — reached only via spawn_blocking / the pool thread / CLI.
pub(crate) fn seed_from_bundle(
    provider: &Provider,
    id: &str,
    worktree: &str,
    workdir: &str,
    branch: &str,
    exec_env: &[(String, String)],
) -> anyhow::Result<()> {
    let t = ProviderSeed {
        provider,
        id,
        exec_env,
    };
    // Provider sandboxes take a depth-1 seed into an empty workdir: a full
    // bundle of a large repository exceeds the provider's upload limit.
    seed_with_options(&t, worktree, workdir, branch, true)
}

/// `seed_from_bundle_with`, optionally seeding an empty remote workdir with a
/// depth-1 pack of the branch tip instead of a full-history bundle.
pub(crate) fn seed_with_options(
    t: &dyn SeedTransport,
    worktree: &str,
    workdir: &str,
    branch: &str,
    tip_seed: bool,
) -> anyhow::Result<()> {
    seed_from_bundle_with_reader(
        t,
        worktree,
        workdir,
        branch,
        MAX_SEED_BUNDLE_BYTES,
        tip_seed,
        read_seed_artifact,
    )
}

/// `seed_from_bundle` over any `SeedTransport`: bundle the local branch,
/// stage it remotely, run [`syncstate::bundle_seed_script`] and fail on
/// anything but a clean exit (the `TG-SEED-ERROR:` marker names the step).
// off-loop: provisioning path — reached only via spawn_blocking / the pool thread / CLI.
#[cfg(test)]
pub(crate) fn seed_from_bundle_with(
    t: &dyn SeedTransport,
    worktree: &str,
    workdir: &str,
    branch: &str,
) -> anyhow::Result<()> {
    seed_from_bundle_with_cap(t, worktree, workdir, branch, MAX_SEED_BUNDLE_BYTES)
}

#[cfg(test)]
fn seed_from_bundle_with_cap(
    t: &dyn SeedTransport,
    worktree: &str,
    workdir: &str,
    branch: &str,
    cap: u64,
) -> anyhow::Result<()> {
    seed_from_bundle_with_reader(t, worktree, workdir, branch, cap, false, read_seed_artifact)
}

fn seed_from_bundle_with_reader(
    t: &dyn SeedTransport,
    worktree: &str,
    workdir: &str,
    branch: &str,
    cap: u64,
    tip_seed: bool,
    mut read_artifact: impl FnMut(&Path, u64) -> anyhow::Result<Vec<u8>>,
) -> anyhow::Result<()> {
    let mut tip = String::new();
    let result = (|| {
        let wt = Path::new(worktree);
        check_branch_name(wt, branch)?;
        tip = branch_tip(wt, branch)?;
        let tmp = tempfile::Builder::new().prefix("tg-seed-").tempdir()?;
        let shallow_path = git_read(wt, &["rev-parse", "--git-path", "shallow"])?;
        let shallow_path = Path::new(&shallow_path);
        let shallow_path = if shallow_path.is_absolute() {
            shallow_path.to_path_buf()
        } else {
            wt.join(shallow_path)
        };
        let remote = if tip_seed && !shallow_path.is_file() {
            probe_remote_repo(t, workdir, &tip)?
        } else {
            RemoteRepo::Unknown
        };
        if remote == RemoteRepo::Present {
            tracing::info!(
                target: "thegn::git_audit",
                worktree,
                branch,
                to = %tip,
                bytes = 0,
                outcome = "seeded",
                "sandbox repository already contains the branch tip"
            );
            return Ok(());
        }
        let shallow_seed = if shallow_path.is_file() {
            let pack = tmp.path().join("seed.pack");
            let boundaries = shallow_pack(wt, &tip, &pack)?;
            Some((pack, boundaries))
        } else if tip_seed && remote == RemoteRepo::Empty {
            // Prefer the sandbox fetching from the git remote itself: only the
            // commits the remote lacks cross the (assumed slow) host link.
            if let Some((url, base)) = remote_seed_base(wt, &tip) {
                match seed_from_remote(
                    t,
                    wt,
                    tmp.path(),
                    workdir,
                    branch,
                    &tip,
                    &url,
                    &base,
                    cap,
                    &mut read_artifact,
                ) {
                    Ok(uploaded) => {
                        tracing::info!(
                            target: "thegn::git_audit",
                            worktree,
                            branch,
                            to = %tip,
                            base = %base,
                            bytes = uploaded,
                            outcome = "seeded",
                            "sandbox repository seeded from the git remote plus local commits"
                        );
                        return Ok(());
                    }
                    Err(error) => tracing::warn!(
                        target: "thegn::git_audit",
                        worktree,
                        error = %format!("{error:#}"),
                        "seeding from the git remote failed; uploading the branch tip instead"
                    ),
                }
            }
            let pack = tmp.path().join("seed.pack");
            tip_pack(wt, &tip, &pack)?;
            Some((pack, format!("{tip}\n").into_bytes()))
        } else {
            None
        };
        if let Some((pack, boundaries)) = shallow_seed {
            let bytes = read_artifact(&pack, cap)?;
            let dir = stage_dir_with(t)?;
            let staged_pack = syncstate::staged_artifact_path(&dir, "seed.pack");
            let staged_shallow = syncstate::staged_artifact_path(&dir, "seed.shallow");
            if let Err(error) = t
                .write(&staged_pack, &bytes)
                .with_context(|| format!("upload the repository pack to {staged_pack}"))
                .and_then(|()| {
                    t.write(&staged_shallow, &boundaries)
                        .with_context(|| format!("upload the shallow boundary to {staged_shallow}"))
                })
            {
                // Nothing ran yet: a partial upload is useless, so do not
                // leave it in the remote temp directory.
                remove_stage_dir_with(t, &dir);
                return Err(error);
            }
            let script = syncstate::shallow_seed_script(
                workdir,
                &staged_pack,
                &staged_shallow,
                branch,
                &tip,
            );
            let (code, out) = t
                .sh(&script)
                .with_context(|| format!("seed {} repository from the shallow pack", t.label()))?;
            if code != 0 {
                let marker = out
                    .lines()
                    .map(str::trim)
                    .find(|line| line.starts_with("TG-SEED-ERROR:"))
                    .unwrap_or("TG-SEED-ERROR:exec");
                anyhow::bail!(
                    "seeding {workdir} from the shallow pack failed ({marker}, exit {code}): {}; staged pack retained in {dir}",
                    crate::provision_recover::stderr_gist(&out)
                );
            }
            tracing::info!(
                target: "thegn::git_audit",
                worktree,
                branch,
                to = %tip,
                bytes = bytes.len(),
                outcome = "seeded",
                "sandbox repository seeded from a shallow git pack"
            );
            return Ok(());
        }
        // A sandbox HEAD that the tip descends from needs only the newer
        // commits; anything else gets the full branch history.
        let exclude = match &remote {
            RemoteRepo::Head(head)
                if head != &tip
                    && git_read(wt, &["merge-base", "--is-ancestor", head, &tip]).is_ok() =>
            {
                Some(head.as_str())
            }
            _ => None,
        };
        let bundle = tmp.path().join("seed.bundle");
        bundle_branch(wt, branch, exclude, &bundle)?;
        let bytes = read_artifact(&bundle, cap)?;

        let dir = stage_dir_with(t)?;
        let staged = syncstate::staged_artifact_path(&dir, "seed.bundle");
        if let Err(error) = t
            .write(&staged, &bytes)
            .with_context(|| format!("upload the repository bundle to {staged}"))
        {
            remove_stage_dir_with(t, &dir);
            return Err(error);
        }
        let script = syncstate::bundle_seed_script(workdir, &staged, branch, &tip);
        let (code, out) = t
            .sh(&script)
            .with_context(|| format!("seed {} repository from the bundle", t.label()))?;
        if code != 0 {
            let marker = out
                .lines()
                .map(str::trim)
                .find(|line| line.starts_with("TG-SEED-ERROR:"))
                .unwrap_or("TG-SEED-ERROR:exec");
            anyhow::bail!(
                "seeding {workdir} from the bundle failed ({marker}, exit {code}): {}; staged bundle retained in {dir}",
                crate::provision_recover::stderr_gist(&out)
            );
        }
        tracing::info!(
            target: "thegn::git_audit",
            worktree,
            branch,
            to = %tip,
            bytes = bytes.len(),
            outcome = "seeded",
            "sandbox repository seeded from a git bundle"
        );
        Ok(())
    })();
    crate::git_audit::record(&crate::git_audit::GitAuditEvent {
        ts_ms: thegn_core::util::now_ms(),
        action: "seed",
        worktree,
        branch,
        from: "",
        to: &tip,
        outcome: if result.is_ok() { "ok" } else { "error" },
    });
    result
}

/// Fetch a downloaded sandbox bundle into the worktree's scratch ref and
/// fast-forward `branch` when that is safe. Host-only (no provider).
fn apply_pulled_bundle(
    worktree: &Path,
    branch: &str,
    local_tip: &str,
    bundle: &Path,
    vm_head: &str,
) -> anyhow::Result<PullOutcome> {
    git_write(
        worktree,
        [
            OsStr::new("bundle"),
            OsStr::new("verify"),
            bundle.as_os_str(),
        ],
        "git bundle verify",
    )?;
    let kept_ref = pull_ref_for(worktree);
    let refspec = format!("+HEAD:{kept_ref}");
    git_write(
        worktree,
        [
            OsStr::new("-c"),
            OsStr::new("transfer.fsckObjects=true"),
            OsStr::new("-c"),
            OsStr::new("fetch.fsckObjects=true"),
            OsStr::new("fetch"),
            OsStr::new("--no-tags"),
            OsStr::new("-q"),
            bundle.as_os_str(),
            OsStr::new(&refspec),
        ],
        "git fetch from the sandbox bundle",
    )?;
    let fetched = git_read(worktree, &["rev-parse", "--verify", "-q", &kept_ref])?;
    anyhow::ensure!(
        fetched.eq_ignore_ascii_case(vm_head),
        "the sandbox bundle's head {fetched} does not match the reported sandbox HEAD {vm_head}; kept {kept_ref}"
    );
    let is_ancestor =
        thegn_core::util::git_is_ancestor(worktree, local_tip, &fetched).ok_or_else(|| {
            anyhow::anyhow!("could not compare {local_tip} with the sandbox head; kept {kept_ref}")
        })?;
    let status = git_read(worktree, &["status", "--porcelain", "--untracked-files=no"])?;
    let commits = if is_ancestor {
        let range = format!("{local_tip}..{fetched}");
        git_read(worktree, &["rev-list", "--count", &range])?
            .parse::<u64>()
            .unwrap_or(0)
    } else {
        0
    };
    let outcome = classify_pull(
        local_tip,
        &fetched,
        is_ancestor,
        status.is_empty(),
        &kept_ref,
        commits,
    );
    match &outcome {
        PullOutcome::FastForwarded { to, .. } => {
            // The download took a while: re-read the checkout right before
            // writing so a branch switch (or a commit) in the meantime
            // aborts instead of fast-forwarding the wrong branch.
            let current =
                git_read(worktree, &["symbolic-ref", "--short", "-q", "HEAD"]).unwrap_or_default();
            anyhow::ensure!(
                current == branch,
                "{} switched from {branch} to {} during the pull; the sandbox head is kept in {kept_ref}",
                worktree.display(),
                if current.is_empty() {
                    "a detached HEAD"
                } else {
                    current.as_str()
                }
            );
            let tip_now = branch_tip(worktree, branch)?;
            anyhow::ensure!(
                tip_now.eq_ignore_ascii_case(local_tip),
                "{branch} moved from {local_tip} to {tip_now} during the pull; the sandbox head is kept in {kept_ref}"
            );
            git_write(
                worktree,
                ["merge", "--ff-only", "-q", to.as_str()],
                &format!("fast-forward {branch}"),
            )
            .with_context(|| format!("the sandbox head is kept in {kept_ref}"))?;
            git_write(
                worktree,
                ["update-ref", "-d", kept_ref.as_str()],
                "drop the pull ref",
            )?;
        }
        PullOutcome::UpToDate => {
            git_write(
                worktree,
                ["update-ref", "-d", kept_ref.as_str()],
                "drop the pull ref",
            )?;
        }
        PullOutcome::Diverged { .. } | PullOutcome::LocalDirty { .. } => {}
    }
    Ok(outcome)
}

/// Resolve `(provider, sandbox id, workdir)` for a provider worktree.
fn provider_target(
    cfg: &Config,
    worktree: &str,
    env_name: &str,
) -> anyhow::Result<(Provider, String, String)> {
    let pc = &cfg
        .env
        .get(env_name)
        .ok_or_else(|| anyhow::anyhow!("env {env_name} is not configured"))?
        .provider;
    let id = crate::provider_factory::provider_sandbox_name_checked(cfg, worktree, env_name)?
        .filter(|id| !id.is_empty())
        .ok_or_else(|| anyhow::anyhow!("env {env_name} has no sandbox for {worktree}"))?;
    let owner = crate::provider_factory::provider_sandbox_owner(cfg, worktree, env_name);
    let provider =
        crate::provider_factory::provider_for_named_owned(pc, &id, owner.as_deref(), worktree)
            .ok_or_else(|| anyhow::anyhow!("env {env_name}: the provider API token is not set"))?;
    anyhow::ensure!(
        provider.caps().files,
        "env {env_name}: the provider has no files API to download a bundle with"
    );
    let workdir = crate::provider_workdir::resolve(pc, &id);
    Ok((provider, id, workdir))
}

/// The explicit merge target for the repo whose main checkout is `repo_root`,
/// resolved as `pull_back` does (per-repo workspace overlay over the global
/// `merge_queue.target_branch`). `refs/heads/` is stripped; `auto`/empty is
/// `None` so the sandbox mount plan falls back to the default-branch rule.
fn explicit_merge_target(cfg: &Config, repo_root: &Path) -> Option<String> {
    let target = cfg.repo_merge_queue(repo_root).target_branch;
    let target = target.trim();
    let target = target.strip_prefix("refs/heads/").unwrap_or(target);
    (!target.is_empty() && target != "auto").then(|| target.to_string())
}

/// The `[sandbox.git]` merge-target lookup for this process. Reads the
/// currently published admitted config (hot reloads included) and falls back
/// to `boot` when the process has no admission store. Non-blocking: a short
/// store lock plus a lexical overlay match, no file or DB I/O.
pub(crate) fn merge_target_lookup(boot: &Config) -> thegn_core::sandbox::MergeTargetLookup {
    let snapshot = boot.clone();
    Box::new(move |repo_root: &Path| {
        let current = crate::config_startup::display();
        let cfg = current
            .as_deref()
            .map_or(&snapshot, |admitted| admitted.config());
        explicit_merge_target(cfg, repo_root)
    })
}

/// Register `merge_target_lookup` with core once, at process start, so every
/// entry point that resolves sandboxes protects an explicit merge target.
pub(crate) fn install_merge_target_lookup(boot: &Config) {
    thegn_core::sandbox::set_merge_target_lookup(merge_target_lookup(boot));
}

/// Fetch the commits made inside the worktree's provider sandbox back into its
/// branch (fast-forward only). The caller has already established that the
/// worktree's env is a provider env named `env_name`.
// off-loop: CLI path (`thegn env pull`).
pub(crate) fn pull_back_counted(
    cfg: &Config,
    worktree: &str,
    env_name: &str,
) -> anyhow::Result<CountedPull> {
    // Cross-process single flight (`thegn land`, `thegn env pull` and the
    // daemon's exit pull may race on one worktree). Everything below — the
    // branch and the local tip included — is read after the wait, so a second
    // caller sees the first one's fast-forward and reports `up to date`.
    let _lock = pull_lock(worktree)?;
    let wt = Path::new(worktree);
    let branch = git_read(wt, &["symbolic-ref", "--short", "-q", "HEAD"])
        .ok()
        .filter(|b| !b.is_empty())
        .ok_or_else(|| anyhow::anyhow!("{worktree} is not on a branch; nothing to pull into"))?;
    let default_branch = thegn_core::worktree::default_branch_checked(wt);
    // The per-repo merge target (workspace overlay) as `thegn land` resolves
    // it; the global value when the main checkout cannot be found.
    let merge_target = crate::integrate::main_checkout(wt)
        .map(|root| cfg.repo_merge_queue(&root).target_branch)
        .unwrap_or_else(|| cfg.merge_queue.target_branch.clone());
    check_pull_target(
        &branch,
        default_branch.as_deref().map_err(String::as_str),
        &merge_target,
    )
    .map_err(anyhow::Error::msg)?;
    // check_pull_target has failed closed on an unknown default branch.
    let known_default = default_branch.as_deref().ok();
    let git = env_git_policy(cfg, env_name);
    let ignore_case = git_ignore_case(wt)?;
    check_pull_policy(&git, &branch, known_default, &merge_target, ignore_case)
        .map_err(anyhow::Error::msg)?;
    let local_tip = branch_tip(wt, &branch)?;
    let (provider, id, workdir) = provider_target(cfg, worktree, env_name)?;

    let result = pull_from_sandbox(&provider, &id, &workdir, wt, &branch, &local_tip);
    record_pull_audit(worktree, &branch, &local_tip, &result);
    let (outcome, dirty) = result?;
    let push = match (
        &outcome,
        push_decision(&git, &branch, known_default, &merge_target, ignore_case),
    ) {
        (PullOutcome::FastForwarded { .. }, Some(Ok(()))) => {
            Some(push_lane_branch_audited(wt, worktree, &branch))
        }
        (PullOutcome::FastForwarded { .. }, Some(Err(refusal))) => {
            Some(format!("not pushed: {refusal}"))
        }
        _ => None,
    };
    Ok((
        PullReport {
            branch,
            outcome,
            push,
        },
        dirty,
    ))
}

/// Log and append the `pull` git-audit event for one pull-back result.
fn record_pull_audit(
    worktree: &str,
    branch: &str,
    local_tip: &str,
    result: &anyhow::Result<(PullOutcome, Option<u64>)>,
) {
    let (outcome_label, to) = match result {
        Ok((outcome, _)) => (
            outcome.label(),
            match outcome {
                PullOutcome::FastForwarded { to, .. } => to.as_str(),
                PullOutcome::Diverged { vm_head, .. } => vm_head.as_str(),
                PullOutcome::UpToDate | PullOutcome::LocalDirty { .. } => "",
            },
        ),
        Err(_) => ("error", ""),
    };
    tracing::info!(
        target: "thegn::git_audit",
        worktree,
        branch = %branch,
        from = %local_tip,
        to = %to,
        outcome = outcome_label,
        "env pull"
    );
    crate::git_audit::record(&crate::git_audit::GitAuditEvent {
        ts_ms: thegn_core::util::now_ms(),
        action: "pull",
        worktree,
        branch,
        from: local_tip,
        to,
        outcome: outcome_label,
    });
}

/// `push_lane_branch` plus its `push-lane` git-audit event.
fn push_lane_branch_audited(wt: &Path, worktree: &str, branch: &str) -> String {
    let push = push_lane_branch(wt, branch);
    tracing::info!(
        target: "thegn::git_audit",
        worktree,
        branch = %branch,
        result = %push,
        "env pull push-lane"
    );
    crate::git_audit::record(&crate::git_audit::GitAuditEvent {
        ts_ms: thegn_core::util::now_ms(),
        action: "push-lane",
        worktree,
        branch,
        from: "",
        to: "",
        outcome: if push.starts_with("pushed ") {
            "ok"
        } else {
            "error"
        },
    });
    push
}

pub(crate) fn pull_back(
    cfg: &Config,
    worktree: &str,
    env_name: &str,
) -> anyhow::Result<PullReport> {
    pull_back_counted(cfg, worktree, env_name).map(|(report, _)| report)
}

/// Pull commits from a plain SSH worktree using the same branch, policy, and
/// fast-forward gates as a provider pull-back.
pub(crate) fn pull_back_ssh(
    cfg: &Config,
    worktree: &str,
    env_name: &str,
    ssh: &thegn_core::remote::SshTarget,
    workdir: &str,
) -> anyhow::Result<CountedPull> {
    let _lock = pull_lock(worktree)?;
    let wt = Path::new(worktree);
    // `symbolic-ref -q` exits 1 on a detached HEAD: that is "not on a
    // branch", not a git failure (same as the provider path).
    let branch =
        match thegn_core::util::git_out_result(wt, &["symbolic-ref", "--short", "-q", "HEAD"]) {
            Ok(branch) if !branch.is_empty() => branch,
            Ok(_) | Err(thegn_core::git_run::GitOutcome::Exit { code: Some(1), .. }) => {
                anyhow::bail!("{worktree} is not on a branch; nothing to pull into")
            }
            Err(error) => {
                return Err(
                    anyhow::Error::new(error).context("read the local branch for SSH pull-back")
                );
            }
        };
    let default_branch = thegn_core::worktree::default_branch_checked(wt);
    let merge_target = crate::integrate::main_checkout(wt)
        .map(|root| cfg.repo_merge_queue(&root).target_branch)
        .unwrap_or_else(|| cfg.merge_queue.target_branch.clone());
    check_pull_target(
        &branch,
        default_branch.as_deref().map_err(String::as_str),
        &merge_target,
    )
    .map_err(anyhow::Error::msg)?;
    let known_default = match &default_branch {
        Ok(branch) => Some(branch.as_str()),
        Err(_) => None,
    };
    let git = env_git_policy(cfg, env_name);
    let ignore_case = git_ignore_case(wt)?;
    check_pull_policy(&git, &branch, known_default, &merge_target, ignore_case)
        .map_err(anyhow::Error::msg)?;
    let local_tip = branch_tip(wt, &branch)?;
    let transport = crate::ssh_seed::SshSeed::new(ssh.clone());
    let mut staged_dir = None;
    let result = (|| {
        let dir = stage_dir_with(&transport)?;
        staged_dir = Some(dir.clone());
        let out_path = syncstate::staged_artifact_path(&dir, "pull.bundle");
        let script = syncstate::pull_back_script(workdir, &local_tip, &out_path);
        let (code, output) = transport
            .sh(&script)
            .context("bundle the SSH worktree commits")?;
        let markers = syncstate::parse_pull_markers(&output).map_err(|reason| {
            anyhow::anyhow!(
                "{reason} (exit {code}): {}",
                crate::provision_recover::stderr_gist(&output)
            )
        })?;
        anyhow::ensure!(
            code == 0,
            "the SSH pull-back script exited {code}: {}",
            crate::provision_recover::stderr_gist(&output)
        );
        match markers.bundle_bytes {
            None => Ok((PullOutcome::UpToDate, markers.dirty)),
            Some(size) => {
                anyhow::ensure!(
                    size <= MAX_PULL_BUNDLE_BYTES,
                    "the SSH worktree bundle is {} MiB, over the {} MiB pull cap",
                    size.div_ceil(MIB),
                    MAX_PULL_BUNDLE_BYTES / MIB
                );
                let bytes = transport
                    .read(&out_path, MAX_PULL_BUNDLE_BYTES as usize)
                    .with_context(|| format!("download {out_path} from the SSH worktree"))?;
                anyhow::ensure!(
                    bytes.len() as u64 == size,
                    "the downloaded SSH bundle is {} bytes, the remote reported {size}",
                    bytes.len()
                );
                let tmp = tempfile::Builder::new().prefix("tg-pull-").tempdir()?;
                let local_bundle = tmp.path().join("pull.bundle");
                std::fs::write(&local_bundle, &bytes)
                    .with_context(|| format!("write {}", local_bundle.display()))?;
                apply_pulled_bundle(wt, &branch, &local_tip, &local_bundle, &markers.head)
                    .map(|outcome| (outcome, markers.dirty))
            }
        }
    })();
    if let Some(dir) = staged_dir.as_deref() {
        remove_stage_dir_with(&transport, dir);
    }
    record_pull_audit(worktree, &branch, &local_tip, &result);
    let (outcome, dirty) = result?;
    let push = match (
        &outcome,
        push_decision(&git, &branch, known_default, &merge_target, ignore_case),
    ) {
        (PullOutcome::FastForwarded { .. }, Some(Ok(()))) => {
            Some(push_lane_branch_audited(wt, worktree, &branch))
        }
        (PullOutcome::FastForwarded { .. }, Some(Err(refusal))) => {
            Some(format!("not pushed: {refusal}"))
        }
        _ => None,
    };
    Ok((
        PullReport {
            branch,
            outcome,
            push,
        },
        dirty,
    ))
}

/// Whether a stored `location` value is a managed-provider location. Ssh
/// locations are not: their worktree path lives on the remote, so there is no
/// local checkout to fall back to.
pub(crate) fn is_provider_location(wt: &str, location: Option<&str>) -> bool {
    matches!(
        thegn_core::remote::GitLoc::from_db(wt, location),
        thegn_core::remote::GitLoc::Provider { .. }
    )
}

/// Should a session exit trigger the automatic pull-back (THE-2021)? Only for
/// a provider-located worktree, only when it was the worktree's last live
/// session, and never while a pull for it is already running. Pure.
pub(crate) fn should_pull_on_exit(
    location_is_provider: bool,
    other_live_sessions: usize,
    in_flight: bool,
) -> bool {
    location_is_provider && other_live_sessions == 0 && !in_flight
}

/// Worktrees with an automatic pull-back running in this process.
fn pulls_in_flight() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static IN_FLIGHT: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    IN_FLIGHT.get_or_init(Default::default)
}

/// The single-flight claim on one worktree's automatic pull-back; released
/// when dropped.
#[derive(Debug)]
pub(crate) struct PullFlight {
    worktree: String,
}

impl Drop for PullFlight {
    fn drop(&mut self) {
        pulls_in_flight()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.worktree);
    }
}

/// Claim `worktree`'s pull-back; `None` when one is already running.
pub(crate) fn try_begin_pull(worktree: &str) -> Option<PullFlight> {
    pulls_in_flight()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(worktree.to_string())
        .then(|| PullFlight {
            worktree: worktree.to_string(),
        })
}

/// How long `pull_back` waits for another process's pull of the same
/// worktree before failing.
pub(crate) const PULL_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

/// The cross-process claim on one worktree's pull (an exclusive advisory file
/// lock); released when dropped. `try_begin_pull` stays the in-process guard.
#[derive(Debug)]
pub(crate) struct PullLock {
    _file: std::fs::File,
}

/// `$XDG_RUNTIME_DIR/thegn`, or the state home's lock dir without one.
fn pull_lock_dir() -> std::path::PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty()) {
        Some(dir) => std::path::PathBuf::from(dir).join("thegn"),
        None => thegn_core::util::xdg_state_home()
            .join("thegn")
            .join("locks"),
    }
}

/// `pull-<sha12>.lock`: the first 12 hex digits of the worktree path's SHA-256.
fn pull_lock_path_in(dir: &Path, worktree: &str) -> std::path::PathBuf {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(worktree.as_bytes());
    let hex: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
    dir.join(format!("pull-{hex}.lock"))
}

/// Take `worktree`'s cross-process pull lock, waiting up to
/// `PULL_LOCK_WAIT` for another process's pull to finish.
// off-loop: CLI land/pull and the daemon's blocking-pool exit pull.
pub(crate) fn pull_lock(worktree: &str) -> anyhow::Result<PullLock> {
    pull_lock_in(&pull_lock_dir(), worktree, PULL_LOCK_WAIT)
}

fn pull_lock_in(dir: &Path, worktree: &str, wait: std::time::Duration) -> anyhow::Result<PullLock> {
    if !dir.is_dir() {
        std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        crate::platform::restrict_dir_owner_only(dir);
    }
    let path = pull_lock_path_in(dir, worktree);
    let file = crate::platform::open_lock_file(&path)
        .with_context(|| format!("open the pull lock {}", path.display()))?;
    let deadline = std::time::Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(PullLock { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => {
                let now = std::time::Instant::now();
                if now >= deadline {
                    anyhow::bail!(
                        "another pull of {worktree} is running (waited {}s for {})",
                        wait.as_secs(),
                        path.display()
                    );
                }
                std::thread::sleep(
                    deadline
                        .saturating_duration_since(now)
                        .min(std::time::Duration::from_millis(100)),
                );
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(error)
                    .with_context(|| format!("lock the pull lock {}", path.display()));
            }
        }
    }
}

/// What `thegn land` may do with a worktree before folding it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PreLand {
    /// Not a provider worktree: land exactly as before.
    NotProvider,
    /// The local branch holds everything the sandbox had: land it locally.
    /// `report` is `None` when no pull was due (a `read-only` git policy, or an
    /// env that no longer resolves to a provider placement).
    Ready { report: Option<PullReport> },
    /// A complete provider listing proves the sandbox is gone: land the local
    /// branch.
    SandboxGone,
    /// The sandbox head was kept in a scratch ref; landing would drop it.
    Refused(String),
}

/// The I/O `pull_before_land` needs, as a seam for tests.
pub(crate) trait PreLandOps {
    /// Is the worktree bound to a provider sandbox for `thegn land`? This is
    /// true for a stored provider location, or for a resolved provider env
    /// whose sandbox exists locally or in a complete provider inventory.
    fn is_provider(&self, worktree: &str) -> anyhow::Result<bool>;
    /// `pull_back_if_provider`.
    fn pull(&self, worktree: &str) -> anyhow::Result<Option<PullReport>>;
    /// `Self::pull` plus the sandbox's dirty-path count (`None` = unknown).
    fn pull_counted(&self, worktree: &str) -> anyhow::Result<Option<CountedPull>> {
        self.pull(worktree)
            .map(|report| report.map(|report| (report, None)))
    }
    /// Is the worktree's sandbox in the provider's listing? `Some(false)` only
    /// when a complete listing lacks it; `None` when that cannot be proven.
    fn sandbox_listed(&self, worktree: &str) -> Option<bool>;
}

struct LivePreLand<'a> {
    cfg: &'a Config,
}

impl PreLandOps for LivePreLand<'_> {
    fn is_provider(&self, worktree: &str) -> anyhow::Result<bool> {
        use thegn_core::store::WorkspaceStore;
        let stored = thegn_core::db::Db::open()
            .and_then(|db| db.location_for(worktree))
            .with_context(|| format!("read the stored location of {worktree}"))?;
        let stored = is_provider_location(worktree, stored.as_deref());
        if stored {
            return Ok(true);
        }
        let env = crate::cmd::env::resolve_for(self.cfg, Some(worktree.to_string()))?;
        let name = env
            .placement
            .is_provider()
            .then(|| {
                crate::provider_factory::provider_sandbox_name_checked(
                    self.cfg, worktree, &env.name,
                )
            })
            .transpose()?
            .flatten()
            .filter(|name| !name.trim().is_empty());
        let provisioned = name
            .as_deref()
            .is_some_and(crate::provider_workdir::is_provisioned_locally);
        land_binding(stored, name.as_deref(), provisioned, &mut || {
            self.sandbox_listed(worktree)
        })
        .map_err(anyhow::Error::msg)
    }

    fn pull(&self, worktree: &str) -> anyhow::Result<Option<PullReport>> {
        pull_back_resolved(self.cfg, worktree)
    }

    fn pull_counted(&self, worktree: &str) -> anyhow::Result<Option<CountedPull>> {
        pull_back_resolved_counted(self.cfg, worktree)
    }

    fn sandbox_listed(&self, worktree: &str) -> Option<bool> {
        let env = crate::cmd::env::resolve_for(self.cfg, Some(worktree.to_string())).ok()?;
        let pc = &self.cfg.env.get(&env.name)?.provider;
        let id =
            crate::provider_factory::provider_sandbox_name_checked(self.cfg, worktree, &env.name)
                .ok()??;
        if id.is_empty() {
            return None;
        }
        let owner = crate::provider_factory::provider_sandbox_owner(self.cfg, worktree, &env.name);
        let provider =
            crate::provider_factory::provider_for_named_owned(pc, &id, owner.as_deref(), worktree)?;
        let report = block_on_provider(|| async { provider.inventory().await }).ok()?;
        sandbox_in_inventory(&report, &id)
    }
}

/// Whether `id` is in a provider inventory: a complete listing proves
/// absence; a partial one only presence. Pure.
pub(crate) fn sandbox_in_inventory(
    report: &thegn_svc::provider::InventoryReport,
    id: &str,
) -> Option<bool> {
    use thegn_svc::provider::InventoryReport;
    let matches =
        |info: &thegn_svc::provider::SandboxInfo| info.id == id || info.name.as_deref() == Some(id);
    match report {
        InventoryReport::Complete(rows) => Some(rows.iter().any(matches)),
        InventoryReport::Partial { rows, .. } => rows.iter().any(matches).then_some(true),
    }
}

/// Whether `thegn land` must treat `worktree` as bound to a provider sandbox.
/// `resolved` is the sandbox name when the worktree's RESOLVED env is
/// provider-placed (`None` = not provider-placed, or no name). A headless
/// worktree (`wt new --env` + `env up`) stores no location, so the stored row
/// alone is not proof of "no sandbox". `listed` is called only when the local
/// provisioned marker is missing; `None` from it refuses. Pure.
pub(crate) fn land_binding(
    stored_is_provider: bool,
    resolved: Option<&str>,
    provisioned_locally: bool,
    listed: &mut dyn FnMut() -> Option<bool>,
) -> Result<bool, String> {
    if stored_is_provider {
        return Ok(true);
    }
    let Some(name) = resolved else {
        return Ok(false);
    };
    if provisioned_locally {
        return Ok(true);
    }
    match listed() {
        Some(bound) => Ok(bound),
        None => Err(format!(
            "cannot tell whether sandbox {name} exists (the provider listing is incomplete or unreachable); land refused so no sandbox commit is skipped: retry when the provider answers, or move the worktree to a local env with `thegn env set <env> --worktree <wt>`"
        )),
    }
}

/// Bring a provider worktree's sandbox commits home before `thegn land`
/// folds the local branch. An explicit action: the pull may wake or resume
/// the sandbox.
// off-loop: CLI path (`thegn land`).
pub(crate) fn pull_before_land(cfg: &Config, worktree: &str) -> anyhow::Result<PreLand> {
    pull_before_land_with(&LivePreLand { cfg }, worktree)
}

pub(crate) fn pull_before_land_with(
    ops: &dyn PreLandOps,
    worktree: &str,
) -> anyhow::Result<PreLand> {
    if !ops.is_provider(worktree)? {
        return Ok(PreLand::NotProvider);
    }
    match ops.pull(worktree) {
        Ok(None) => Ok(PreLand::Ready { report: None }),
        Ok(Some(report)) => {
            let kept = matches!(
                report.outcome,
                PullOutcome::Diverged { .. } | PullOutcome::LocalDirty { .. }
            );
            if kept {
                Ok(PreLand::Refused(format!(
                    "{} ; land refused: merge the kept ref first",
                    report.summary()
                )))
            } else {
                Ok(PreLand::Ready {
                    report: Some(report),
                })
            }
        }
        // Only a complete listing that lacks the sandbox turns a failed pull
        // into "gone"; anything else (a timeout, a partial listing) keeps the
        // pull's own error so nothing is landed over unseen sandbox commits.
        Err(error) => match ops.sandbox_listed(worktree) {
            Some(false) => Ok(PreLand::SandboxGone),
            Some(true) | None => {
                Err(error.context(format!("pull {worktree} from its sandbox before landing")))
            }
        },
    }
}

/// What a destroy, recycle or release learned about the sandbox first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BeforeDestroy {
    /// No provider sandbox is bound (the land binding said no).
    NotBound,
    /// A complete listing proves the sandbox gone.
    Gone,
    /// The provider could not prove the binding or sandbox presence. An
    /// explicit loss choice does not authorize destroying an unidentified
    /// sandbox.
    Uncertain(String),
    /// The pull ran (`report: None` = the read-only policy: no pull is due).
    Pulled {
        report: Option<PullReport>,
        sandbox_dirty: Option<u64>,
    },
}

pub(crate) fn pull_before_destroy(cfg: &Config, worktree: &str) -> anyhow::Result<BeforeDestroy> {
    pull_before_destroy_with(&LivePreLand { cfg }, worktree)
}

pub(crate) fn pull_before_destroy_with(
    ops: &dyn PreLandOps,
    worktree: &str,
) -> anyhow::Result<BeforeDestroy> {
    let is_provider = match ops.is_provider(worktree) {
        Ok(is_provider) => is_provider,
        Err(error) => {
            return Ok(BeforeDestroy::Uncertain(format!(
                "cannot tell whether {worktree} still has a provider sandbox: the provider listing is incomplete or unreachable ({error:#})"
            )));
        }
    };
    if !is_provider {
        return if ops.sandbox_listed(worktree) == Some(false) {
            Ok(BeforeDestroy::Gone)
        } else {
            Ok(BeforeDestroy::NotBound)
        };
    }
    match ops.pull_counted(worktree) {
        Ok(None) => match ops.sandbox_listed(worktree) {
            Some(false) => Ok(BeforeDestroy::Gone),
            Some(true) => Ok(BeforeDestroy::Pulled {
                report: None,
                sandbox_dirty: None,
            }),
            None => Ok(BeforeDestroy::Uncertain(format!(
                "could not prove whether {worktree}'s sandbox is present under the read-only git policy"
            ))),
        },
        Ok(Some((report, sandbox_dirty))) => Ok(BeforeDestroy::Pulled {
            report: Some(report),
            sandbox_dirty,
        }),
        Err(error) => match ops.sandbox_listed(worktree) {
            Some(false) => Ok(BeforeDestroy::Gone),
            Some(true) => Err(error.context(format!(
                "pull {worktree} from its sandbox"
            ))),
            None => Ok(BeforeDestroy::Uncertain(format!(
                "could not prove whether {worktree}'s sandbox is present after the pull failed ({error:#})"
            ))),
        },
    }
}

/// One line a destroy path prints after the guard (`warn` = loud).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GuardNote {
    pub warn: bool,
    pub text: String,
}

/// The operation the guard protects the sandbox from; it only picks wording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LossOp {
    Destroy,
    Restore,
}

impl LossOp {
    fn gerund(self) -> &'static str {
        match self {
            Self::Destroy => "destroying",
            Self::Restore => "restoring",
        }
    }

    fn done(self) -> &'static str {
        match self {
            Self::Destroy => "destroyed",
            Self::Restore => "restored",
        }
    }

    fn lost(self) -> &'static str {
        match self {
            Self::Destroy => "lost with it",
            Self::Restore => "lost in the restore",
        }
    }

    /// How a refusal tells the user to accept the loss.
    fn override_hint(self) -> &'static str {
        match self {
            Self::Destroy => "this command's explicit sandbox-loss override",
            Self::Restore => "`thegn env restore --force`",
        }
    }

    /// How a warning names the choice the user already made.
    fn chosen(self) -> &'static str {
        match self {
            Self::Destroy => "the explicit sandbox-loss option",
            Self::Restore => "--force",
        }
    }
}

/// Pure: may the sandbox be destroyed after `pre`? `Err` is the refusal.
pub(crate) fn destroy_guard(
    pre: anyhow::Result<BeforeDestroy>,
    sandbox: &str,
    accept_loss: bool,
) -> Result<Vec<GuardNote>, String> {
    loss_guard(pre, sandbox, accept_loss, LossOp::Destroy)
}

/// Pure: may the sandbox be rolled back to a checkpoint after `pre`?
pub(crate) fn restore_guard(
    pre: anyhow::Result<BeforeDestroy>,
    sandbox: &str,
    force: bool,
) -> Result<Vec<GuardNote>, String> {
    loss_guard(pre, sandbox, force, LossOp::Restore)
}

fn loss_guard(
    pre: anyhow::Result<BeforeDestroy>,
    sandbox: &str,
    accept_loss: bool,
    op: LossOp,
) -> Result<Vec<GuardNote>, String> {
    let (gerund, done, lost) = (op.gerund(), op.done(), op.lost());
    let (hint, chosen) = (op.override_hint(), op.chosen());
    let pre = match pre {
        Ok(pre) => pre,
        Err(error) if !accept_loss => {
            return Err(format!(
                "could not pull sandbox {sandbox}'s commits before {gerund} it: {error:#}; \
                 nothing was {done}. Pull them with `thegn env pull`, or use {hint} \
                 if you intend to lose that work"
            ));
        }
        Err(error) => {
            return Ok(vec![GuardNote {
                warn: true,
                text: format!(
                    "could not pull sandbox {sandbox}: {error:#}; {gerund} it anyway with \
                     {chosen}: commits made inside it that were not pulled back are lost"
                ),
            }]);
        }
    };
    match pre {
        BeforeDestroy::NotBound => Ok(Vec::new()),
        BeforeDestroy::Gone => Ok(vec![GuardNote {
            warn: false,
            text: format!("sandbox {sandbox} is already gone; nothing was lost"),
        }]),
        BeforeDestroy::Uncertain(reason) if !accept_loss => Err(format!(
            "{reason}; nothing was {done} because sandbox identity or presence is uncertain"
        )),
        BeforeDestroy::Uncertain(reason) => Ok(vec![GuardNote {
            warn: true,
            text: format!("{reason}; proceeding under {chosen}"),
        }]),
        BeforeDestroy::Pulled {
            report: None,
            sandbox_dirty,
        } => match sandbox_dirty {
            Some(0) => Ok(vec![GuardNote {
                warn: false,
                text: format!(
                    "sandbox {sandbox}: no pull (read-only git policy); sandbox is clean"
                ),
            }]),
            Some(n) if !accept_loss => Err(format!(
                "sandbox {sandbox} has {n} uncommitted or untracked path(s) under the read-only git policy; nothing was {done}. Use {hint} to continue"
            )),
            None if !accept_loss => Err(format!(
                "could not tell whether sandbox {sandbox} has uncommitted changes under the read-only git policy; nothing was {done}. Retry, or use {hint}"
            )),
            Some(n) => Ok(vec![GuardNote {
                warn: true,
                text: format!("sandbox {sandbox}: {n} uncommitted or untracked path(s) are {lost}"),
            }]),
            None => Ok(vec![GuardNote {
                warn: true,
                text: format!(
                    "sandbox {sandbox}: cleanliness is unknown; uncommitted changes may be {lost}"
                ),
            }]),
        },
        BeforeDestroy::Pulled {
            report: Some(report),
            sandbox_dirty,
        } => {
            let mut notes = vec![GuardNote {
                warn: false,
                text: format!("pulled {}: {}", report.branch, report.summary()),
            }];
            if matches!(
                &report.outcome,
                &PullOutcome::Diverged { .. } | &PullOutcome::LocalDirty { .. }
            ) {
                if !accept_loss {
                    return Err(format!(
                        "sandbox {sandbox}: {}; its commits are not on {} and nothing was \
                         {done}. Merge the kept ref first, then retry, or use {hint}",
                        report.summary(),
                        report.branch
                    ));
                }
                notes.push(GuardNote {
                    warn: true,
                    text: format!(
                        "sandbox {sandbox} {done} (forced): its commits are only in the kept ref ({}); merge it before another pull of this worktree overwrites it",
                        report.summary()
                    ),
                });
            }
            match sandbox_dirty {
                Some(0) => Ok(notes),
                Some(n) if !accept_loss => Err(format!(
                    "sandbox {sandbox} has {n} uncommitted or untracked path(s) that a pull \
                     cannot bring home; nothing was {done}. Commit them inside the sandbox \
                     and retry, or use {hint}"
                )),
                None if !accept_loss => Err(format!(
                    "could not tell whether sandbox {sandbox} has uncommitted changes; nothing \
                     was {done}. Retry, or use {hint}"
                )),
                Some(n) => {
                    notes.push(GuardNote {
                        warn: true,
                        text: format!(
                            "sandbox {sandbox}: {n} uncommitted or untracked path(s) are \
                             {lost} under {chosen}"
                        ),
                    });
                    Ok(notes)
                }
                None => {
                    notes.push(GuardNote {
                        warn: true,
                        text: format!(
                            "sandbox {sandbox}: an unknown number of uncommitted or untracked \
                             path(s) are {lost} under {chosen}"
                        ),
                    });
                    Ok(notes)
                }
            }
        }
    }
}

/// The offline answer to "is a provider sandbox bound to this worktree"
/// (`land_binding` with no listing; never wakes a sandbox).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OfflineBinding {
    Unbound,
    /// Bound, or cannot be proven unbound without a provider read.
    Bound {
        sandbox: String,
    },
    /// The stored location is a provider location but the resolved env names no sandbox.
    BoundUnknown,
}

pub(crate) fn bound_offline(cfg: &Config, worktree: &str) -> anyhow::Result<OfflineBinding> {
    use thegn_core::store::WorkspaceStore;
    let stored = thegn_core::db::Db::open()
        .and_then(|db| db.location_for(worktree))
        .with_context(|| format!("read the stored location of {worktree}"))?;
    let env = crate::cmd::env::resolve_for(cfg, Some(worktree.to_string()))?;
    offline_binding(cfg, worktree, stored.as_deref(), &env)
}

/// [`bound_offline`] over a state handle the caller already holds, for bulk
/// scans that must not reopen the database for every worktree. `worktree` is
/// an absolute path.
pub(crate) fn bound_offline_in(
    cfg: &Config,
    db: &thegn_core::db::Db,
    worktree: &str,
) -> anyhow::Result<OfflineBinding> {
    use thegn_core::store::WorkspaceStore;
    let stored = db
        .location_for(worktree)
        .with_context(|| format!("read the stored location of {worktree}"))?;
    let env = crate::cmd::env::resolve_for_with_db(cfg, worktree, Some(db))?;
    offline_binding(cfg, worktree, stored.as_deref(), &env)
}

fn offline_binding(
    cfg: &Config,
    worktree: &str,
    stored: Option<&str>,
    env: &thegn_core::env::Environment,
) -> anyhow::Result<OfflineBinding> {
    let stored = is_provider_location(worktree, stored);
    let name = env
        .placement
        .is_provider()
        .then(|| crate::provider_factory::provider_sandbox_name_checked(cfg, worktree, &env.name))
        .transpose()?
        .flatten()
        .filter(|name| !name.trim().is_empty());
    let provisioned = name
        .as_deref()
        .is_some_and(crate::provider_workdir::is_provisioned_locally);
    match (
        land_binding(stored, name.as_deref(), provisioned, &mut || None),
        name,
    ) {
        (Ok(false), _) => Ok(OfflineBinding::Unbound),
        (Ok(true) | Err(_), Some(name)) => Ok(OfflineBinding::Bound { sandbox: name }),
        (Ok(true) | Err(_), None) => Ok(OfflineBinding::BoundUnknown),
    }
}

/// `pull_back` for a worktree whose recorded location is a provider
/// location and whose env resolves to a provider placement; `Ok(None)` for
/// anything else (nothing to pull). Blocks on the DB, git and the provider:
/// the daemon runs it on the blocking pool after the last session exits.
// off-loop: daemon `spawn_blocking` on session exit.
pub(crate) fn pull_back_if_provider(
    cfg: &Config,
    worktree: &str,
) -> anyhow::Result<Option<PullReport>> {
    use thegn_core::store::WorkspaceStore;
    let stored = thegn_core::db::Db::open()
        .and_then(|db| db.location_for(worktree))
        .with_context(|| format!("read the stored location of {worktree}"))?;
    if !is_provider_location(worktree, stored.as_deref()) {
        return Ok(None);
    }
    pull_back_resolved(cfg, worktree)
}

/// `pull_back` for a worktree whose resolved env is provider-placed,
/// without the stored-location gate (`thegn land` has already proven the
/// sandbox exists); `Ok(None)` for a non-provider env or a `read-only` policy.
pub(crate) fn pull_back_resolved(
    cfg: &Config,
    worktree: &str,
) -> anyhow::Result<Option<PullReport>> {
    pull_back_resolved_counted(cfg, worktree).map(|report| report.map(|(report, _)| report))
}

pub(crate) fn pull_back_resolved_counted(
    cfg: &Config,
    worktree: &str,
) -> anyhow::Result<Option<CountedPull>> {
    let env = crate::cmd::env::resolve_for(cfg, Some(worktree.to_string()))?;
    if !env.placement.is_provider() {
        return Ok(None);
    }
    // `read-only`: the owner chose not to pull from this sandbox. Nothing to
    // pull and nothing to report on every session exit.
    if env_git_policy(cfg, &env.name).mode == SandboxGitMode::ReadOnly {
        return Ok(None);
    }
    pull_back_counted(cfg, worktree, &env.name).map(Some)
}

fn pull_from_sandbox(
    provider: &Provider,
    id: &str,
    workdir: &str,
    wt: &Path,
    branch: &str,
    local_tip: &str,
) -> anyhow::Result<(PullOutcome, Option<u64>)> {
    let dir = stage_dir(provider, id, &[])?;
    let transport = ProviderPullTransport { provider, id };
    let result = download_and_apply(&transport, workdir, &dir, wt, branch, local_tip);
    remove_stage_dir(provider, id, &dir, &[]);
    result
}

/// Download a pull-back bundle the sandbox reported as `size` bytes through
/// `read(limit)`, which must refuse (and stop transferring) a file over
/// `limit` bytes. The limit is the reported size, itself within
/// `MAX_PULL_BUNDLE_BYTES`: sandbox code can grow the file after reporting
/// it, and the host must not buffer more than it agreed to.
fn fetch_pull_bundle(
    size: u64,
    read: impl FnOnce(usize) -> anyhow::Result<Vec<u8>>,
) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(
        size <= MAX_PULL_BUNDLE_BYTES,
        "the sandbox bundle is {} MiB, over the {} MiB pull cap",
        size.div_ceil(MIB),
        MAX_PULL_BUNDLE_BYTES / MIB
    );
    let limit = usize::try_from(size).context("the sandbox bundle size does not fit in memory")?;
    let bytes = read(limit)?;
    anyhow::ensure!(
        bytes.len() as u64 == size,
        "the downloaded bundle is {} bytes, the sandbox reported {size}",
        bytes.len()
    );
    Ok(bytes)
}

trait PullTransport {
    fn sh(&self, script: &str) -> anyhow::Result<(i32, String)>;
    fn read_limited(&self, path: &str, limit: usize) -> anyhow::Result<Vec<u8>>;
}

struct ProviderPullTransport<'a> {
    provider: &'a Provider,
    id: &'a str,
}

impl PullTransport for ProviderPullTransport<'_> {
    fn sh(&self, script: &str) -> anyhow::Result<(i32, String)> {
        sandbox_sh(self.provider, self.id, script, &[])
    }

    fn read_limited(&self, path: &str, limit: usize) -> anyhow::Result<Vec<u8>> {
        block_on_provider(|| async { self.provider.read_limited(self.id, path, limit).await })
    }
}

fn download_and_apply(
    transport: &dyn PullTransport,
    workdir: &str,
    dir: &str,
    wt: &Path,
    branch: &str,
    local_tip: &str,
) -> anyhow::Result<(PullOutcome, Option<u64>)> {
    let out_path = syncstate::staged_artifact_path(dir, "pull.bundle");
    let script = syncstate::pull_back_script(workdir, local_tip, &out_path);
    let (code, out) = transport
        .sh(&script)
        .context("bundle the sandbox commits")?;
    let markers = syncstate::parse_pull_markers(&out).map_err(|reason| {
        anyhow::anyhow!(
            "{reason} (exit {code}): {}",
            crate::provision_recover::stderr_gist(&out)
        )
    })?;
    anyhow::ensure!(
        code == 0,
        "the sandbox pull-back script exited {code}: {}",
        crate::provision_recover::stderr_gist(&out)
    );
    let Some(size) = markers.bundle_bytes else {
        return Ok((PullOutcome::UpToDate, markers.dirty));
    };
    let bytes = fetch_pull_bundle(size, |limit| {
        transport
            .read_limited(&out_path, limit)
            .with_context(|| format!("download {out_path} from the sandbox"))
    })?;
    let tmp = tempfile::Builder::new().prefix("tg-pull-").tempdir()?;
    let local_bundle = tmp.path().join("pull.bundle");
    std::fs::write(&local_bundle, &bytes)
        .with_context(|| format!("write {}", local_bundle.display()))?;
    apply_pulled_bundle(wt, branch, local_tip, &local_bundle, &markers.head)
        .map(|outcome| (outcome, markers.dirty))
}

#[cfg(test)]
mod tests {
    use super::{BeforeDestroy, pull_before_destroy_with};
    use super::{
        MAX_PULL_BUNDLE_BYTES, MAX_SEED_BUNDLE_BYTES, PULL_REF_PREFIX, PreLandOps, PullOutcome,
        PullReport, PullTransport, SeedTransport, apply_pulled_bundle, branch_tip, bundle_branch,
        check_pull_policy, check_pull_target, classify_pull, download_and_apply, fetch_pull_bundle,
        git_ignore_case_with, is_protected_branch, land_binding, no_exec_channel_message,
        pull_back_ssh, pull_ref_for, push_decision, read_seed_artifact, seed_cap_message,
        seed_from_bundle_with, should_pull_on_exit, try_begin_pull,
    };
    use crate::testenv::IsolatedState;
    use std::path::Path;
    use thegn_core::config::{SandboxGitConfig, SandboxGitMode};

    const A: &str = "1111111111111111111111111111111111111111";

    #[test]
    fn merge_target_lookup_returns_the_per_repo_target() {
        use thegn_core::config::{
            Config, MergeQueueConfig, MergeQueueOverlay, WorkspaceConfig, workspace_slug,
        };
        let dir = std::env::temp_dir().join(format!("thegn-mtl-{}", std::process::id()));
        let repo = dir.join("Repo");
        let other = dir.join("Other");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let mut cfg = Config {
            merge_queue: MergeQueueConfig {
                target_branch: "auto".into(),
                ..MergeQueueConfig::default()
            },
            ..Config::default()
        };
        cfg.workspace.insert(
            workspace_slug(&repo),
            WorkspaceConfig {
                repo_path: Some(repo.to_string_lossy().into_owned()),
                merge_queue: MergeQueueOverlay {
                    target_branch: Some("refs/heads/tg/b139-integration".into()),
                    ..MergeQueueOverlay::default()
                },
                ..WorkspaceConfig::default()
            },
        );
        let lookup = super::merge_target_lookup(&cfg);
        assert_eq!(lookup(&repo).as_deref(), Some("tg/b139-integration"));
        // `auto` defers to the default-branch rule.
        assert_eq!(lookup(&other), None);
        let _ = std::fs::remove_dir_all(&dir); // best-effort: temp cleanup
    }

    #[test]
    fn protected_branches_are_never_pull_targets() {
        assert!(is_protected_branch("main", None, "auto"));
        assert!(is_protected_branch("develop", Some("develop"), "auto"));
        assert!(is_protected_branch(
            "tg/b1-integration",
            Some("main"),
            "tg/b1-integration"
        ));
        assert!(!is_protected_branch("tg/lane", Some("main"), "auto"));
        assert!(!is_protected_branch("tg/lane", Some("HEAD"), ""));
    }

    #[test]
    fn merge_target_comparison_ignores_refs_heads_prefix() {
        assert!(is_protected_branch("x", Some("main"), "refs/heads/x"));
        assert!(is_protected_branch("refs/heads/x", Some("main"), "x"));
        assert!(is_protected_branch("dev", Some("refs/heads/dev"), "auto"));
        assert!(!is_protected_branch("y", Some("main"), "refs/heads/x"));
    }

    #[test]
    fn pull_target_check_fails_closed_on_unknown_default_branch() {
        let unknown = check_pull_target("tg/lane", Ok("HEAD"), "auto").unwrap_err();
        assert!(unknown.contains("default branch is unknown"), "{unknown}");
        assert!(unknown.contains("origin/HEAD"), "{unknown}");
        assert!(unknown.contains("merge_queue.target_branch"), "{unknown}");
        let failed = check_pull_target("tg/lane", Err("boom"), "auto").unwrap_err();
        assert!(failed.contains("boom"), "{failed}");
        assert!(failed.contains("merge_queue.target_branch"), "{failed}");
        assert!(check_pull_target("main", Ok("main"), "auto").is_err());
        assert!(check_pull_target("x", Ok("main"), "refs/heads/x").is_err());
        assert_eq!(check_pull_target("tg/lane", Ok("main"), "auto"), Ok(()));
    }
    const B: &str = "2222222222222222222222222222222222222222";

    #[test]
    fn pull_policy_denies_main_and_read_only_mode() {
        let git = SandboxGitConfig::default();
        let main = check_pull_policy(&git, "main", Some("main"), "auto", false).unwrap_err();
        assert!(main.contains("refs/heads/main"), "{main}");
        // An explicit merge target is denied even when it is not the default.
        assert!(check_pull_policy(&git, "release", Some("main"), "release", false).is_err());
        assert!(check_pull_policy(&git, "refs/heads/main", Some("main"), "auto", false).is_err());
        assert_eq!(
            check_pull_policy(&git, "tg/lane", Some("main"), "auto", false),
            Ok(())
        );
        let read_only = SandboxGitConfig {
            mode: SandboxGitMode::ReadOnly,
            ..SandboxGitConfig::default()
        };
        assert_eq!(
            check_pull_policy(&read_only, "tg/lane", Some("main"), "auto", false),
            Err("mode = read-only: the sandbox cannot produce commits to pull".to_string())
        );
    }

    /// THE-3355: with `core.ignorecase`, `MAIN` names main's loose ref, so the
    /// pull-back and push-lane gates refuse it.
    #[test]
    fn ignore_case_refuses_protected_branch_in_another_case() {
        let git = SandboxGitConfig {
            deny_refs: Vec::new(),
            ..SandboxGitConfig::default()
        };
        assert!(check_pull_policy(&git, "MAIN", Some("main"), "auto", true).is_err());
        assert_eq!(
            check_pull_policy(&git, "MAIN", Some("main"), "auto", false),
            Ok(())
        );
        let push_lane = SandboxGitConfig {
            mode: SandboxGitMode::PushLane,
            push_refs: vec!["refs/heads/*".into()],
            deny_refs: Vec::new(),
            ..SandboxGitConfig::default()
        };
        assert!(matches!(
            push_decision(&push_lane, "Main", Some("main"), "auto", true),
            Some(Err(_))
        ));
    }

    #[test]
    fn ignore_case_probe_failure_refuses_pull_back() {
        use thegn_core::git_run::GitOutcome;

        assert!(!git_ignore_case_with(|| Ok("false".into())).unwrap());
        assert!(
            !git_ignore_case_with(|| {
                Err(GitOutcome::Exit {
                    code: Some(1),
                    stderr_tail: String::new(),
                })
            })
            .unwrap()
        );
        let result = git_ignore_case_with(|| Err(GitOutcome::Timeout));
        assert!(result.is_err());
    }

    #[test]
    fn push_lane_pushes_only_tg_lanes() {
        let commit_only = SandboxGitConfig::default();
        assert_eq!(
            push_decision(&commit_only, "tg/lane", Some("main"), "auto", false),
            None
        );
        let push_lane = SandboxGitConfig {
            mode: SandboxGitMode::PushLane,
            push_refs: vec!["refs/heads/tg/*".into()],
            ..SandboxGitConfig::default()
        };
        assert_eq!(
            push_decision(&push_lane, "tg/lane", Some("main"), "auto", false),
            Some(Ok(()))
        );
        assert!(matches!(
            push_decision(&push_lane, "feat/x", Some("main"), "auto", false),
            Some(Err(_))
        ));
        assert!(matches!(
            push_decision(&push_lane, "main", Some("main"), "auto", false),
            Some(Err(_))
        ));
    }

    #[test]
    fn classifier_covers_every_outcome() {
        let r = "refs/thegn/pull/wt";
        assert_eq!(
            classify_pull(A, A, true, false, r, 0),
            PullOutcome::UpToDate
        );
        assert_eq!(
            classify_pull(A, B, true, true, r, 3),
            PullOutcome::FastForwarded {
                from: A.into(),
                to: B.into(),
                commits: 3
            }
        );
        assert_eq!(
            classify_pull(A, B, true, false, r, 3),
            PullOutcome::LocalDirty { kept_ref: r.into() }
        );
        for clean in [true, false] {
            assert_eq!(
                classify_pull(A, B, false, clean, r, 0),
                PullOutcome::Diverged {
                    kept_ref: r.into(),
                    vm_head: B.into()
                }
            );
        }
    }

    #[test]
    fn report_summaries_read_as_documented() {
        let report = |outcome| PullReport {
            branch: "feat".into(),
            outcome,
            push: None,
        };
        assert_eq!(report(PullOutcome::UpToDate).summary(), "up to date");
        assert_eq!(
            report(PullOutcome::FastForwarded {
                from: A.into(),
                to: B.into(),
                commits: 1
            })
            .summary(),
            "fast-forwarded feat 111111111111..222222222222 (1 commit)"
        );
        let kept = report(PullOutcome::LocalDirty {
            kept_ref: "refs/thegn/pull/x".into(),
        })
        .summary();
        assert!(kept.starts_with("kept refs/thegn/pull/x: "), "{kept}");
        assert!(kept.ends_with("; merge it yourself"), "{kept}");
        let diverged = report(PullOutcome::Diverged {
            kept_ref: "refs/thegn/pull/x".into(),
            vm_head: B.into(),
        })
        .summary();
        assert!(diverged.contains("222222222222"), "{diverged}");
        assert!(diverged.ends_with("; merge it yourself"), "{diverged}");
    }

    #[test]
    fn seed_cap_message_names_size_cap_and_opt_out() {
        let msg = seed_cap_message(MAX_SEED_BUNDLE_BYTES + 1);
        assert_eq!(
            msg,
            "the repository bundle is 513 MiB, over the 512 MiB seed cap; set `[sandbox.git] transport = \"clone\"` (and a credential) for this env"
        );
    }

    #[test]
    fn pull_bundle_download_is_bounded_by_the_reported_size() {
        // The sandbox reported 100 bytes, then grew pull.bundle. The download
        // must be asked to stop at the reported size, so the host never
        // buffers the grown file.
        let grown = vec![0_u8; 10_000];
        let mut asked = None;
        let error = fetch_pull_bundle(100, |limit| {
            asked = Some(limit);
            anyhow::ensure!(
                grown.len() <= limit,
                "the file exceeds the {limit}-byte limit"
            );
            Ok(grown.clone())
        })
        .expect_err("a bundle grown past its reported size must be refused");
        assert_eq!(asked, Some(100));
        assert!(format!("{error:#}").contains("100-byte limit"), "{error:#}");

        let bytes = fetch_pull_bundle(4, |limit| {
            assert_eq!(limit, 4);
            Ok(b"PACK".to_vec())
        })
        .unwrap();
        assert_eq!(bytes, b"PACK");

        let short = fetch_pull_bundle(4, |_| Ok(b"PA".to_vec())).unwrap_err();
        assert!(
            short.to_string().contains("the sandbox reported 4"),
            "{short}"
        );
    }

    struct GrowingPullTransport {
        limited_bytes: std::cell::Cell<usize>,
    }

    impl PullTransport for GrowingPullTransport {
        fn sh(&self, _script: &str) -> anyhow::Result<(i32, String)> {
            Ok((0, format!("TG-PULL-HEAD {A}\nTG-PULL-BUNDLE 4\n")))
        }

        fn read_limited(&self, _path: &str, limit: usize) -> anyhow::Result<Vec<u8>> {
            let transferred = limit.saturating_add(1).min(16);
            self.limited_bytes.set(transferred);
            anyhow::ensure!(
                transferred <= limit,
                "the file exceeds the {limit}-byte limit"
            );
            Ok(vec![b'P'; transferred])
        }
    }

    #[test]
    fn provider_pull_back_stops_a_growing_bundle_before_applying_it() {
        let transport = GrowingPullTransport {
            limited_bytes: std::cell::Cell::new(0),
        };
        let root = tempfile::tempdir().unwrap();
        git(root.path(), &["init", "-q", "-b", "lane"]);
        git(root.path(), &["config", "user.name", "Pull Test"]);
        git(
            root.path(),
            &["config", "user.email", "pull@example.invalid"],
        );
        std::fs::write(root.path().join("local.txt"), "local\n").unwrap();
        git(root.path(), &["add", "local.txt"]);
        git(root.path(), &["commit", "-q", "-m", "local"]);
        let head_before = git(root.path(), &["rev-parse", "HEAD"]);
        let error = download_and_apply(
            &transport,
            "/workspace",
            "/tmp/stage",
            root.path(),
            "lane",
            A,
        )
        .unwrap_err();

        assert!(format!("{error:#}").contains("4-byte limit"), "{error:#}");
        assert_eq!(transport.limited_bytes.get(), 5);
        assert_eq!(git(root.path(), &["rev-parse", "HEAD"]), head_before);
    }

    #[test]
    fn pull_bundle_over_the_cap_is_refused_before_any_download() {
        let error = fetch_pull_bundle(MAX_PULL_BUNDLE_BYTES + 1, |_| {
            panic!("an over-cap bundle must not be downloaded")
        })
        .unwrap_err();
        assert!(error.to_string().contains("pull cap"), "{error}");
    }

    #[test]
    fn seed_artifact_is_sized_on_disk_before_it_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seed.pack");
        // Sparse, so the over-cap file costs no disk; the refusal comes from
        // its size on disk, not from reading it into memory.
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_SEED_BUNDLE_BYTES + 1).unwrap();
        drop(file);
        let error = read_seed_artifact(&path, MAX_SEED_BUNDLE_BYTES).unwrap_err();
        assert_eq!(
            error.to_string(),
            seed_cap_message(MAX_SEED_BUNDLE_BYTES + 1)
        );

        std::fs::write(&path, b"PACK").unwrap();
        assert_eq!(read_seed_artifact(&path, 4).unwrap(), b"PACK");
        assert!(read_seed_artifact(&path, 3).is_err());
    }

    struct FakeSeedTransport;

    impl SeedTransport for FakeSeedTransport {
        fn sh(&self, _script: &str) -> anyhow::Result<(i32, String)> {
            Ok((0, String::new()))
        }

        fn write(&self, _path: &str, _bytes: &[u8]) -> anyhow::Result<()> {
            Ok(())
        }

        fn label(&self) -> String {
            "fake transport".to_string()
        }
    }

    struct LocalSeedTransport;

    impl SeedTransport for LocalSeedTransport {
        #[expect(clippy::disallowed_methods, reason = "test fixture command")]
        fn sh(&self, script: &str) -> anyhow::Result<(i32, String)> {
            let output = std::process::Command::new("sh")
                .arg("-c")
                .arg(script)
                .output()?;
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            Ok((output.status.code().unwrap_or(1), text))
        }

        fn write(&self, path: &str, bytes: &[u8]) -> anyhow::Result<()> {
            std::fs::write(path, bytes)?;
            Ok(())
        }

        fn label(&self) -> String {
            "local seed test".to_string()
        }
    }

    #[test]
    fn shallow_clone_seeds_with_its_missing_parent_boundary() {
        let _state = IsolatedState::new();
        let root = tempfile::tempdir().unwrap();
        let origin = root.path().join("origin");
        std::fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "-q", "-b", "lane"]);
        git(&origin, &["config", "user.name", "Seed Test"]);
        git(&origin, &["config", "user.email", "seed@example.invalid"]);
        for content in ["first\n", "second\n", "third\n"] {
            std::fs::write(origin.join("seed.txt"), content).unwrap();
            git(&origin, &["add", "seed.txt"]);
            git(&origin, &["commit", "-q", "-m", content.trim()]);
        }

        let shallow = root.path().join("shallow");
        let mut clone = thegn_core::util::git_cmd(&origin);
        clone.args([
            "clone",
            "--depth",
            "1",
            "--branch",
            "lane",
            &format!("file://{}", origin.display()),
            shallow.to_str().unwrap(),
        ]);
        run(&mut clone);
        assert_eq!(git(&shallow, &["rev-list", "--count", "HEAD"]), "1");
        let tip = branch_tip(&shallow, "lane").unwrap();

        let read_called = std::cell::Cell::new(false);
        let pack_size = std::cell::Cell::new(0_u64);
        let error = super::seed_from_bundle_with_reader(
            &LocalSeedTransport,
            shallow.to_str().unwrap(),
            "/workspace",
            "lane",
            0,
            false,
            |path, cap| {
                pack_size.set(std::fs::metadata(path)?.len());
                super::read_seed_artifact_with(path, cap, |_| {
                    read_called.set(true);
                    Ok(Vec::new())
                })
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("seed cap"), "{error:#}");
        assert!(pack_size.get() > 0, "shallow pack was streamed to disk");
        assert!(!read_called.get(), "over-cap pack contents were not read");

        let sandbox = root.path().join("sandbox");
        seed_from_bundle_with(
            &LocalSeedTransport,
            shallow.to_str().unwrap(),
            sandbox.to_str().unwrap(),
            "lane",
        )
        .unwrap();

        assert_eq!(git(&sandbox, &["rev-parse", "HEAD"]), tip);
        assert_eq!(git(&sandbox, &["rev-list", "--count", "HEAD"]), "1");
        assert!(
            git(&sandbox, &["rev-parse", "--is-shallow-repository"]).contains("true"),
            "the sandbox keeps the source shallow boundary"
        );
        assert_eq!(
            std::fs::read_to_string(sandbox.join("seed.txt")).unwrap(),
            "third\n"
        );
    }

    /// THE-3099: a full clone seeds an empty provider workdir with a depth-1
    /// pack of the tip, not a full-history bundle; an existing remote
    /// repository still takes the fast-forward-only bundle path.
    #[test]
    fn full_clone_tip_seed_sends_only_the_tip_and_keeps_existing_repos_on_bundles() {
        let _state = IsolatedState::new();
        let root = tempfile::tempdir().unwrap();
        let host = root.path().join("host");
        std::fs::create_dir_all(&host).unwrap();
        git(&host, &["init", "-q", "-b", "lane"]);
        git(&host, &["config", "user.name", "Seed Test"]);
        git(&host, &["config", "user.email", "seed@example.invalid"]);
        for content in ["first\n", "second\n", "third\n"] {
            std::fs::write(host.join("seed.txt"), content).unwrap();
            git(&host, &["add", "seed.txt"]);
            git(&host, &["commit", "-q", "-m", content.trim()]);
        }
        let tip = branch_tip(&host, "lane").unwrap();

        let sandbox = root.path().join("sandbox");
        super::seed_with_options(
            &LocalSeedTransport,
            host.to_str().unwrap(),
            sandbox.to_str().unwrap(),
            "lane",
            true,
        )
        .unwrap();
        assert_eq!(git(&sandbox, &["rev-parse", "HEAD"]), tip);
        assert_eq!(git(&sandbox, &["rev-list", "--count", "HEAD"]), "1");
        assert!(
            git(&sandbox, &["rev-parse", "--is-shallow-repository"]).contains("true"),
            "a tip seed marks the tip as the shallow boundary"
        );
        assert_eq!(
            std::fs::read_to_string(sandbox.join("seed.txt")).unwrap(),
            "third\n"
        );
        git(&sandbox, &["fsck", "--connectivity-only"]);

        // A repository already in the workdir is never overwritten by a tip
        // seed: a commit made there survives, and the bundle path refuses to
        // move the branch backwards over it.
        std::fs::write(sandbox.join("seed.txt"), "sandbox\n").unwrap();
        git(
            &sandbox,
            &[
                "-c",
                "user.name=S",
                "-c",
                "user.email=s@example.invalid",
                "commit",
                "-qam",
                "sandbox",
            ],
        );
        let sandbox_head = git(&sandbox, &["rev-parse", "HEAD"]);
        let reseed = super::seed_with_options(
            &LocalSeedTransport,
            host.to_str().unwrap(),
            sandbox.to_str().unwrap(),
            "lane",
            true,
        );
        assert_eq!(
            git(&sandbox, &["rev-parse", "HEAD"]),
            sandbox_head,
            "{reseed:?}"
        );
    }

    /// THE-3099: re-seeding a sandbox that already holds the repository sends
    /// only what it lacks: nothing when HEAD has the tip, a thin bundle when
    /// the host moved ahead, and a killed seed's lone `.git` is cleared.
    #[test]
    fn reseed_uploads_only_what_the_sandbox_lacks() {
        struct Uploads(std::cell::RefCell<Vec<usize>>);
        impl SeedTransport for Uploads {
            fn sh(&self, script: &str) -> anyhow::Result<(i32, String)> {
                LocalSeedTransport.sh(script)
            }
            fn write(&self, path: &str, bytes: &[u8]) -> anyhow::Result<()> {
                self.0.borrow_mut().push(bytes.len());
                LocalSeedTransport.write(path, bytes)
            }
            fn label(&self) -> String {
                "uploads".to_string()
            }
        }
        let _state = IsolatedState::new();
        let root = tempfile::tempdir().unwrap();
        let host = root.path().join("host");
        std::fs::create_dir_all(&host).unwrap();
        git(&host, &["init", "-q", "-b", "lane"]);
        git(&host, &["config", "user.name", "Seed Test"]);
        git(&host, &["config", "user.email", "seed@example.invalid"]);
        let commit = |content: &str| {
            std::fs::write(host.join("seed.txt"), content).unwrap();
            git(&host, &["add", "seed.txt"]);
            git(&host, &["commit", "-q", "-m", content.trim()]);
        };
        commit("first\n");
        commit("second\n");
        let sandbox = root.path().join("sandbox");
        let seed = |t: &Uploads| {
            super::seed_with_options(
                t,
                host.to_str().unwrap(),
                sandbox.to_str().unwrap(),
                "lane",
                true,
            )
            .unwrap();
        };
        let t = Uploads(std::cell::RefCell::new(Vec::new()));
        seed(&t);
        // No `origin`: the first seed uploads the tip pack and its boundary.
        assert_eq!(t.0.borrow().len(), 2, "{:?}", t.0.borrow());

        // Already present: nothing is uploaded.
        t.0.borrow_mut().clear();
        seed(&t);
        assert!(t.0.borrow().is_empty(), "{:?}", t.0.borrow());

        // The host moved ahead: a thin bundle of the new commit fast-forwards.
        commit("third\n");
        let tip = branch_tip(&host, "lane").unwrap();
        let full = root.path().join("full.bundle");
        bundle_branch(&host, "lane", None, &full).unwrap();
        let full_len = std::fs::metadata(&full).unwrap().len();
        seed(&t);
        assert_eq!(git(&sandbox, &["rev-parse", "HEAD"]), tip);
        let sent = t.0.borrow().clone();
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(
            (sent[0] as u64) < full_len,
            "thin {sent:?} vs full {full_len}"
        );

        // A seed killed after `git init` leaves only `.git`: it is cleared and
        // the workdir seeds as if empty.
        let broken = root.path().join("broken");
        std::fs::create_dir_all(&broken).unwrap();
        git(&broken, &["init", "-q"]);
        super::seed_with_options(
            &LocalSeedTransport,
            host.to_str().unwrap(),
            broken.to_str().unwrap(),
            "lane",
            true,
        )
        .unwrap();
        assert_eq!(git(&broken, &["rev-parse", "HEAD"]), tip);
        assert_eq!(git(&broken, &["rev-list", "--count", "HEAD"]), "1");
    }

    #[test]
    fn parse_remote_repo_reads_each_marker() {
        use super::{RemoteRepo, parse_remote_repo};
        assert_eq!(parse_remote_repo("TG-SEED-EMPTY\n"), RemoteRepo::Empty);
        assert_eq!(parse_remote_repo("TG-SEED-PRESENT"), RemoteRepo::Present);
        assert_eq!(
            parse_remote_repo("noise\nTG-SEED-HEAD abc123\n"),
            RemoteRepo::Head("abc123".to_string())
        );
        assert_eq!(parse_remote_repo("TG-SEED-HEAD $(x)"), RemoteRepo::Unknown);
        assert_eq!(parse_remote_repo("TG-SEED-REPO"), RemoteRepo::Unknown);
        assert_eq!(parse_remote_repo(""), RemoteRepo::Unknown);
    }

    /// THE-3099: with a reachable `origin`, the sandbox fetches the merge base
    /// from the remote and only the local commits are uploaded; an unreachable
    /// remote falls back to the tip pack and still seeds.
    #[test]
    fn tip_seed_fetches_from_the_remote_and_uploads_only_local_commits() {
        let _state = IsolatedState::new();
        let root = tempfile::tempdir().unwrap();
        let origin = root.path().join("origin");
        std::fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "-q", "-b", "main"]);
        git(&origin, &["config", "user.name", "Seed Test"]);
        git(&origin, &["config", "user.email", "seed@example.invalid"]);
        for content in ["first\n", "second\n"] {
            std::fs::write(origin.join("seed.txt"), content).unwrap();
            git(&origin, &["add", "seed.txt"]);
            git(&origin, &["commit", "-q", "-m", content.trim()]);
        }
        let base = git(&origin, &["rev-parse", "HEAD"]);
        let host = root.path().join("host");
        let mut clone = thegn_core::util::git_cmd(root.path());
        clone.args([
            "clone",
            "-q",
            &format!("file://{}", origin.display()),
            host.to_str().unwrap(),
        ]);
        run(&mut clone);
        git(&host, &["checkout", "-q", "-b", "lane"]);
        std::fs::write(host.join("local.txt"), "local\n").unwrap();
        git(&host, &["add", "local.txt"]);
        git(
            &host,
            &[
                "-c",
                "user.name=S",
                "-c",
                "user.email=s@example.invalid",
                "commit",
                "-qm",
                "local",
            ],
        );
        let tip = branch_tip(&host, "lane").unwrap();

        let uploads = std::cell::RefCell::new(Vec::new());
        struct Recording<'a>(&'a std::cell::RefCell<Vec<(String, usize)>>);
        impl SeedTransport for Recording<'_> {
            fn sh(&self, script: &str) -> anyhow::Result<(i32, String)> {
                LocalSeedTransport.sh(script)
            }
            fn write(&self, path: &str, bytes: &[u8]) -> anyhow::Result<()> {
                self.0.borrow_mut().push((path.to_string(), bytes.len()));
                LocalSeedTransport.write(path, bytes)
            }
            fn label(&self) -> String {
                "recording".to_string()
            }
        }
        let sandbox = root.path().join("sandbox");
        super::seed_with_options(
            &Recording(&uploads),
            host.to_str().unwrap(),
            sandbox.to_str().unwrap(),
            "lane",
            true,
        )
        .unwrap();
        assert_eq!(git(&sandbox, &["rev-parse", "HEAD"]), tip);
        assert_eq!(git(&sandbox, &["rev-parse", "HEAD~1"]), base);
        assert_eq!(
            std::fs::read_to_string(sandbox.join("local.txt")).unwrap(),
            "local\n"
        );
        let sent = uploads.borrow();
        assert_eq!(sent.len(), 1, "only the thin bundle is uploaded: {sent:?}");
        assert!(sent[0].0.ends_with("seed.bundle"), "{sent:?}");

        // An unreachable remote falls back to uploading the tip pack.
        git(
            &host,
            &[
                "remote",
                "set-url",
                "origin",
                "file:///nonexistent/thegn-seed-origin",
            ],
        );
        let fallback = root.path().join("fallback");
        super::seed_with_options(
            &LocalSeedTransport,
            host.to_str().unwrap(),
            fallback.to_str().unwrap(),
            "lane",
            true,
        )
        .unwrap();
        assert_eq!(git(&fallback, &["rev-parse", "HEAD"]), tip);
    }

    #[test]
    fn sandbox_fetch_url_rewrites_ssh_and_never_forwards_credentials() {
        use super::sandbox_fetch_url;
        assert_eq!(
            sandbox_fetch_url("git@github.com:owner/repo.git").as_deref(),
            Some("https://github.com/owner/repo.git")
        );
        assert_eq!(
            sandbox_fetch_url("ssh://git@github.com:22/owner/repo.git").as_deref(),
            Some("https://github.com/owner/repo.git")
        );
        assert_eq!(
            sandbox_fetch_url("https://github.com/owner/repo").as_deref(),
            Some("https://github.com/owner/repo")
        );
        assert_eq!(
            sandbox_fetch_url("https://user:token@github.com/owner/repo"),
            None
        );
        assert_eq!(sandbox_fetch_url("/srv/repo.git"), None);
    }

    #[test]
    fn seed_with_fake_transport_writes_a_seed_line() {
        let state = IsolatedState::new();
        let root = tempfile::tempdir().unwrap();
        let worktree = root.path().join("worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        git(&worktree, &["init", "-q", "-b", "lane"]);
        git(&worktree, &["config", "user.name", "Seed Test"]);
        git(&worktree, &["config", "user.email", "seed@example.invalid"]);
        std::fs::write(worktree.join("seed.txt"), "seed\n").unwrap();
        git(&worktree, &["add", "seed.txt"]);
        git(&worktree, &["commit", "-q", "-m", "seed"]);
        let tip = branch_tip(&worktree, "lane").unwrap();

        seed_from_bundle_with(
            &FakeSeedTransport,
            worktree.to_str().unwrap(),
            "/workspace",
            "lane",
        )
        .unwrap();

        let path = state.state_home().join("thegn/provider/git-audit.jsonl");
        let value: serde_json::Value =
            serde_json::from_str(std::fs::read_to_string(path).unwrap().trim()).unwrap();
        assert_eq!(value["action"], "seed");
        assert_eq!(value["branch"], "lane");
        assert_eq!(value["to"], tip);
        assert_eq!(value["outcome"], "ok");
    }

    /// Records every remote script and fails every upload.
    #[derive(Default)]
    struct FailingUploadTransport {
        scripts: std::cell::RefCell<Vec<String>>,
        writes: std::cell::RefCell<Vec<String>>,
        fail_at: usize,
    }

    impl SeedTransport for FailingUploadTransport {
        fn sh(&self, script: &str) -> anyhow::Result<(i32, String)> {
            self.scripts.borrow_mut().push(script.to_string());
            Ok((0, String::new()))
        }

        fn write(&self, path: &str, _bytes: &[u8]) -> anyhow::Result<()> {
            let mut writes = self.writes.borrow_mut();
            writes.push(path.to_string());
            if writes.len() == self.fail_at {
                anyhow::bail!("upload interrupted at {}", writes.len())
            }
            Ok(())
        }

        fn label(&self) -> String {
            "failing upload".to_string()
        }
    }

    #[test]
    fn shallow_seed_upload_failure_removes_the_staging_dir() {
        let _state = IsolatedState::new();
        for fail_at in [1, 2] {
            let root = tempfile::tempdir().unwrap();
            let origin = root.path().join("origin");
            std::fs::create_dir_all(&origin).unwrap();
            git(&origin, &["init", "-q", "-b", "lane"]);
            git(&origin, &["config", "user.name", "Seed Test"]);
            git(&origin, &["config", "user.email", "seed@example.invalid"]);
            for content in ["first\n", "second\n"] {
                std::fs::write(origin.join("seed.txt"), content).unwrap();
                git(&origin, &["add", "seed.txt"]);
                git(&origin, &["commit", "-q", "-m", content.trim()]);
            }
            let shallow = root.path().join("shallow");
            let mut clone = thegn_core::util::git_cmd(&origin);
            clone.args([
                "clone",
                "--depth",
                "1",
                "--branch",
                "lane",
                &format!("file://{}", origin.display()),
                shallow.to_str().unwrap(),
            ]);
            run(&mut clone);

            let transport = FailingUploadTransport {
                fail_at,
                ..FailingUploadTransport::default()
            };
            let error =
                seed_from_bundle_with(&transport, shallow.to_str().unwrap(), "/workspace", "lane")
                    .unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains("upload interrupted"), "{message}");
            assert_eq!(transport.writes.borrow().len(), fail_at);
            assert!(transport.writes.borrow()[0].ends_with("/seed.pack"));
            if fail_at == 2 {
                assert!(transport.writes.borrow()[1].ends_with("/seed.shallow"));
            }
            let staged = Path::new(&transport.writes.borrow()[0]).to_path_buf();
            let dir = staged.parent().unwrap().to_str().unwrap();
            let cleanup = format!("rm -rf -- {}", thegn_core::util::sh_quote(dir));
            assert_eq!(transport.scripts.borrow().len(), 2);
            assert_eq!(transport.scripts.borrow()[1], cleanup);
            assert!(
                !transport
                    .scripts
                    .borrow()
                    .iter()
                    .any(|script| script.contains("TG-SEED-OK")),
                "seed script must not run after upload failure"
            );
        }
    }

    #[test]
    fn session_exit_pulls_only_after_the_last_provider_session() {
        for (provider, others, in_flight, expected) in [
            (true, 0, false, true),
            (true, 1, false, false),
            (true, 0, true, false),
            (false, 0, false, false),
            (false, 2, true, false),
        ] {
            assert_eq!(
                should_pull_on_exit(provider, others, in_flight),
                expected,
                "provider={provider} others={others} in_flight={in_flight}"
            );
        }
    }

    #[test]
    fn pull_flight_is_single_flight_per_worktree() {
        let wt = "/wt/single-flight-test-a";
        let first = try_begin_pull(wt).expect("first claim");
        assert!(try_begin_pull(wt).is_none(), "a second claim must wait");
        let other = try_begin_pull("/wt/single-flight-test-b").expect("another worktree");
        drop(first);
        let again = try_begin_pull(wt).expect("released on drop");
        drop(again);
        drop(other);
    }

    #[test]
    fn no_exec_channel_message_is_the_open_refusal() {
        assert_eq!(
            no_exec_channel_message("sprite"),
            "the sandbox repository is not provisioned and no provider exec channel is available (the `sprite` CLI is not on PATH); run `thegn env up` first"
        );
    }

    #[test]
    fn pull_refs_are_single_safe_components() {
        let key = |p: &str| {
            pull_ref_for(Path::new(p))
                .strip_prefix(PULL_REF_PREFIX)
                .expect("prefixed")
                .to_string()
        };
        for (path, base) in [
            ("/w/tg-b1.x lock", "tg-b1-x-lock"),
            ("/w/..", "worktree"),
            ("/", "worktree"),
        ] {
            let k = key(path);
            let (name, hash) = k.rsplit_once('-').expect("hash suffix");
            assert_eq!(name, base, "{path}");
            assert_eq!(hash.len(), 8, "{path}");
            assert!(hash.chars().all(|c| c.is_ascii_hexdigit()), "{path}");
            assert!(
                k.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
                "{k}"
            );
        }
        // Same directory name, different parents: distinct scratch refs.
        assert_ne!(key("/a/lane"), key("/b/lane"));
        assert_eq!(key("/a/lane"), key("/a/lane"));
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture runs git and the generated sh scripts directly"
    )]
    fn run(cmd: &mut std::process::Command) -> String {
        for var in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_COMMON_DIR",
            "GIT_CEILING_DIRECTORIES",
        ] {
            cmd.env_remove(var);
        }
        let out = cmd
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{cmd:?} failed: {text}");
        text
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let mut cmd = thegn_core::util::git_cmd(dir);
        cmd.args(["-c", "commit.gpgsign=false"]).args(args);
        run(&mut cmd).trim().to_string()
    }

    fn sh(script: &str) -> String {
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c").arg(script);
        run(&mut cmd)
    }

    #[cfg(unix)]
    fn fake_ssh(scratch: &Path) -> String {
        use std::os::unix::fs::PermissionsExt as _;
        let bin = scratch.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let ssh = bin.join("ssh");
        std::fs::write(
            &ssh,
            "#!/bin/sh\nfor arg do remote=$arg; done\nHOME=\"${THEGN_TEST_REMOTE_HOME:-$HOME}\"; export HOME\nexec /bin/sh -c \"$remote\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        )
    }

    fn ssh_pull_repos(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let local = root.join("local");
        let remote = root.join("remote");
        std::fs::create_dir_all(&local).unwrap();
        git(&local, &["init", "-q", "-b", "main"]);
        git(&local, &["config", "user.name", "SSH Pull Test"]);
        git(
            &local,
            &["config", "user.email", "ssh-pull@example.invalid"],
        );
        std::fs::write(local.join("base.txt"), "base\n").unwrap();
        git(&local, &["add", "base.txt"]);
        git(&local, &["commit", "-q", "-m", "base"]);
        let main = git(&local, &["rev-parse", "HEAD"]);
        git(&local, &["update-ref", "refs/remotes/origin/main", &main]);
        git(
            &local,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );
        git(&local, &["checkout", "-q", "-b", "lane"]);
        git(
            &local,
            &[
                "clone",
                "--quiet",
                local.to_str().unwrap(),
                remote.to_str().unwrap(),
            ],
        );
        // The clone already checked out `lane` (the source repo's HEAD), tracking origin/lane.
        (local, remote)
    }

    #[test]
    #[cfg(unix)]
    fn ssh_pull_back_fast_forwards_a_remote_commit() {
        let root = tempfile::tempdir().unwrap();
        let path = fake_ssh(root.path());
        let _state = IsolatedState::with_env_unset(&[("PATH", &path)], &["XDG_RUNTIME_DIR"]);
        let (local, remote) = ssh_pull_repos(root.path());
        git(&remote, &["config", "user.name", "SSH Pull Test"]);
        git(
            &remote,
            &["config", "user.email", "ssh-pull@example.invalid"],
        );
        std::fs::write(remote.join("remote.txt"), "remote commit\n").unwrap();
        git(&remote, &["add", "remote.txt"]);
        git(&remote, &["commit", "-q", "-m", "remote commit"]);
        let remote_head = git(&remote, &["rev-parse", "HEAD"]);
        let (report, dirty) = pull_back_ssh(
            &thegn_core::config::Config::default(),
            local.to_str().unwrap(),
            "ssh-test",
            &thegn_core::remote::SshTarget::plain("127.0.0.1".into(), 22, false),
            remote.to_str().unwrap(),
        )
        .expect("SSH worktree pull succeeds");
        assert_eq!(dirty, Some(0));
        assert!(
            matches!(report.outcome, PullOutcome::FastForwarded { .. }),
            "{report:?}"
        );
        assert_eq!(git(&local, &["rev-parse", "HEAD"]), remote_head);
    }

    #[test]
    #[cfg(unix)]
    fn ssh_pull_back_records_a_pull_audit_event() {
        let root = tempfile::tempdir().unwrap();
        let path = fake_ssh(root.path());
        let state = IsolatedState::with_env_unset(&[("PATH", &path)], &["XDG_RUNTIME_DIR"]);
        let (local, remote) = ssh_pull_repos(root.path());
        let local_tip = git(&local, &["rev-parse", "HEAD"]);
        git(&remote, &["config", "user.name", "SSH Pull Test"]);
        git(
            &remote,
            &["config", "user.email", "ssh-pull@example.invalid"],
        );
        std::fs::write(remote.join("remote.txt"), "remote commit\n").unwrap();
        git(&remote, &["add", "remote.txt"]);
        git(&remote, &["commit", "-q", "-m", "remote commit"]);
        let remote_head = git(&remote, &["rev-parse", "HEAD"]);
        pull_back_ssh(
            &thegn_core::config::Config::default(),
            local.to_str().unwrap(),
            "ssh-test",
            &thegn_core::remote::SshTarget::plain("127.0.0.1".into(), 22, false),
            remote.to_str().unwrap(),
        )
        .expect("SSH worktree pull succeeds");

        let audit = state.state_home().join("thegn/provider/git-audit.jsonl");
        let text = std::fs::read_to_string(&audit).expect("the SSH pull is audited");
        let values: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let value = values
            .iter()
            .find(|value| value["action"] == "pull")
            .unwrap();
        assert_eq!(value["action"], "pull");
        assert_eq!(value["branch"], "lane");
        assert_eq!(value["from"], local_tip);
        assert_eq!(value["to"], remote_head);
        assert_eq!(value["outcome"], "fast_forwarded");
    }

    #[test]
    #[cfg(unix)]
    fn ssh_pull_back_records_staging_failure() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let ssh = bin.join("ssh");
        std::fs::write(&ssh, "#!/bin/sh\nexit 23\n").unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let state = IsolatedState::with_env_unset(&[("PATH", &path)], &["XDG_RUNTIME_DIR"]);
        let (local, remote) = ssh_pull_repos(root.path());
        let error = pull_back_ssh(
            &thegn_core::config::Config::default(),
            local.to_str().unwrap(),
            "ssh-test",
            &thegn_core::remote::SshTarget::plain("127.0.0.1".into(), 22, false),
            remote.to_str().unwrap(),
        )
        .unwrap_err();
        // The fake `ssh` exits 23 while creating the private staging dir.
        assert!(format!("{error:#}").contains("exit 23"), "{error:#}");

        let audit = state.state_home().join("thegn/provider/git-audit.jsonl");
        let text = std::fs::read_to_string(audit).expect("staging failure is audited");
        let events: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let event = events
            .iter()
            .find(|event| event["action"] == "pull")
            .unwrap();
        assert_eq!(event["outcome"], "error");
    }

    #[test]
    #[cfg(unix)]
    fn ssh_push_lane_records_the_pushed_ref_and_audit_event() {
        let root = tempfile::tempdir().unwrap();
        let path = fake_ssh(root.path());
        let state = IsolatedState::with_env_unset(&[("PATH", &path)], &["XDG_RUNTIME_DIR"]);
        let (local, remote) = ssh_pull_repos(root.path());
        git(&local, &["branch", "-m", "tg/lane"]);
        git(&remote, &["branch", "-m", "tg/lane"]);
        let origin = root.path().join("origin.git");
        let mut init_bare = thegn_core::util::git_cmd(root.path());
        init_bare.args(["init", "--bare", "-q", origin.to_str().unwrap()]);
        run(&mut init_bare);
        git(
            &local,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git(&local, &["push", "-q", "origin", "tg/lane"]);
        git(&remote, &["config", "user.name", "SSH Pull Test"]);
        git(
            &remote,
            &["config", "user.email", "ssh-pull@example.invalid"],
        );
        std::fs::write(remote.join("remote.txt"), "remote commit\n").unwrap();
        git(&remote, &["add", "remote.txt"]);
        git(&remote, &["commit", "-q", "-m", "remote commit"]);
        let remote_head = git(&remote, &["rev-parse", "HEAD"]);
        let mut cfg = thegn_core::config::Config::default();
        cfg.sandbox.git = SandboxGitConfig {
            mode: SandboxGitMode::PushLane,
            push_refs: vec!["refs/heads/tg/*".into()],
            ..SandboxGitConfig::default()
        };
        let (report, _) = pull_back_ssh(
            &cfg,
            local.to_str().unwrap(),
            "ssh-test",
            &thegn_core::remote::SshTarget::plain("127.0.0.1".into(), 22, false),
            remote.to_str().unwrap(),
        )
        .expect("SSH worktree pull and lane push succeed");
        assert_eq!(report.push.as_deref(), Some("pushed tg/lane to origin"));
        assert_eq!(
            git(&origin, &["rev-parse", "refs/heads/tg/lane"]),
            remote_head
        );

        let audit = state.state_home().join("thegn/provider/git-audit.jsonl");
        let text = std::fs::read_to_string(audit).expect("push-lane event is audited");
        let events: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let event = events
            .iter()
            .find(|event| event["action"] == "push-lane")
            .unwrap();
        assert_eq!(event["branch"], "tg/lane");
        assert_eq!(event["outcome"], "ok");
    }

    #[test]
    #[cfg(unix)]
    fn ssh_pull_back_on_a_detached_head_says_not_on_a_branch() {
        let root = tempfile::tempdir().unwrap();
        let path = fake_ssh(root.path());
        let _state = IsolatedState::with_env_unset(&[("PATH", &path)], &["XDG_RUNTIME_DIR"]);
        let (local, remote) = ssh_pull_repos(root.path());
        git(&local, &["checkout", "-q", "--detach"]);
        let error = pull_back_ssh(
            &thegn_core::config::Config::default(),
            local.to_str().unwrap(),
            "ssh-test",
            &thegn_core::remote::SshTarget::plain("127.0.0.1".into(), 22, false),
            remote.to_str().unwrap(),
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("is not on a branch; nothing to pull into"),
            "{error:#}"
        );

        let not_a_repo = root.path().join("not-a-repository");
        std::fs::create_dir(&not_a_repo).unwrap();
        let error = pull_back_ssh(
            &thegn_core::config::Config::default(),
            not_a_repo.to_str().unwrap(),
            "ssh-test",
            &thegn_core::remote::SshTarget::plain("127.0.0.1".into(), 22, false),
            remote.to_str().unwrap(),
        )
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("read the local branch for SSH pull-back"),
            "{message}"
        );
        assert!(message.contains("not a git repository"), "{message}");
    }

    #[test]
    #[cfg(unix)]
    fn ssh_pull_back_keeps_a_diverged_remote_head_out_of_the_branch() {
        let root = tempfile::tempdir().unwrap();
        let path = fake_ssh(root.path());
        let _state = IsolatedState::with_env_unset(&[("PATH", &path)], &["XDG_RUNTIME_DIR"]);
        let (local, remote) = ssh_pull_repos(root.path());
        for repo in [&local, &remote] {
            git(repo, &["config", "user.name", "SSH Pull Test"]);
            git(repo, &["config", "user.email", "ssh-pull@example.invalid"]);
        }
        std::fs::write(local.join("local.txt"), "local commit\n").unwrap();
        git(&local, &["add", "local.txt"]);
        git(&local, &["commit", "-q", "-m", "local commit"]);
        let local_head = git(&local, &["rev-parse", "HEAD"]);
        std::fs::write(remote.join("remote.txt"), "remote commit\n").unwrap();
        git(&remote, &["add", "remote.txt"]);
        git(&remote, &["commit", "-q", "-m", "remote commit"]);
        let (report, dirty) = pull_back_ssh(
            &thegn_core::config::Config::default(),
            local.to_str().unwrap(),
            "ssh-test",
            &thegn_core::remote::SshTarget::plain("127.0.0.1".into(), 22, false),
            remote.to_str().unwrap(),
        )
        .expect("divergence is reported without moving the lane branch");
        assert_eq!(dirty, Some(0));
        assert!(matches!(report.outcome, PullOutcome::Diverged { .. }));
        assert!(report.summary().contains("not a descendant"));
        assert_eq!(git(&local, &["rev-parse", "HEAD"]), local_head);
    }

    #[test]
    #[cfg(unix)]
    fn ssh_worktree_removal_reports_removed_and_absent_directories() {
        let root = tempfile::tempdir().unwrap();
        let path = fake_ssh(root.path());
        let state = IsolatedState::with_env_unset(&[("PATH", &path)], &["XDG_RUNTIME_DIR"]);
        // The fake ssh runs locally, so the remote `$HOME` is the isolated one.
        let remote = state.root().join("thegn-worktrees/app/feat-0123abcd");
        std::fs::create_dir_all(&remote).unwrap();
        std::fs::write(remote.join("work.txt"), "preserve until pull\n").unwrap();
        let ssh = thegn_core::remote::SshTarget::plain("127.0.0.1".into(), 22, false);
        let transport = crate::ssh_seed::SshSeed::new(ssh);
        use crate::ssh_seed::WorktreeRemoval;

        assert_eq!(
            transport.remove_worktree(remote.to_str().unwrap()).unwrap(),
            WorktreeRemoval::Removed
        );
        assert!(!remote.exists());
        assert_eq!(
            transport.remove_worktree(remote.to_str().unwrap()).unwrap(),
            WorktreeRemoval::Absent
        );
        assert_eq!(
            transport.remove_worktree("/").unwrap(),
            WorktreeRemoval::NotSeeded
        );
    }

    /// THE-3477: `env down` passes whatever path the location row records. A
    /// directory the seeder did not create (wrong shape, or the right shape
    /// outside the host's `$HOME`) must survive; only the row is cleared.
    #[test]
    #[cfg(unix)]
    fn ssh_worktree_removal_keeps_directories_the_seeder_did_not_create() {
        let root = tempfile::tempdir().unwrap();
        let path = fake_ssh(root.path());
        let state = IsolatedState::with_env(&[("PATH", &path)]);
        let ssh = thegn_core::remote::SshTarget::plain("127.0.0.1".into(), 22, false);
        let transport = crate::ssh_seed::SshSeed::new(ssh);
        let hand = state.root().join("srv/repo");
        let sync = state.root().join("thegn-worktrees/sync-slug");
        let elsewhere = root.path().join("other/thegn-worktrees/app/feat-0123abcd");
        for dir in [&hand, &sync, &elsewhere] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("keep.txt"), "not ours\n").unwrap();
            assert_eq!(
                transport.remove_worktree(dir.to_str().unwrap()).unwrap(),
                crate::ssh_seed::WorktreeRemoval::NotSeeded,
                "{}",
                dir.display()
            );
            assert!(dir.join("keep.txt").exists(), "{}", dir.display());
        }
        assert_eq!(
            transport
                .remove_worktree(state.root().to_str().unwrap())
                .unwrap(),
            crate::ssh_seed::WorktreeRemoval::NotSeeded
        );
        assert!(state.root().exists());
    }

    #[test]
    #[cfg(unix)]
    fn ssh_worktree_removal_rejects_symlinked_seed_ancestors() {
        use std::os::unix::fs::symlink;

        for symlink_repo in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let outside = root.path().join("outside");
            let remote = outside.join("feat-0123abcd");
            std::fs::create_dir_all(&remote).unwrap();
            std::fs::write(remote.join("keep.txt"), "outside checkout\n").unwrap();
            let ssh_path = fake_ssh(root.path());
            let state = IsolatedState::with_env(&[("PATH", &ssh_path)]);
            let seed_root = state.root().join("thegn-worktrees");
            if symlink_repo {
                std::fs::create_dir_all(&seed_root).unwrap();
                symlink(&outside, seed_root.join("app")).unwrap();
            } else {
                symlink(&outside, &seed_root).unwrap();
            }
            let path = state.root().join("thegn-worktrees/app/feat-0123abcd");
            let transport = crate::ssh_seed::SshSeed::new(thegn_core::remote::SshTarget::plain(
                "127.0.0.1".into(),
                22,
                false,
            ));

            assert_eq!(
                transport.remove_worktree(path.to_str().unwrap()).unwrap(),
                crate::ssh_seed::WorktreeRemoval::NotSeeded
            );
            assert_eq!(
                std::fs::read_to_string(remote.join("keep.txt")).unwrap(),
                "outside checkout\n"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn ssh_worktree_removal_normalizes_all_home_trailing_slashes() {
        let root = tempfile::tempdir().unwrap();
        let ssh_path = fake_ssh(root.path());
        let home = root.path().join("remote-home");
        let home_slashes = format!("{}//", home.display());
        let home_for_env = home_slashes.as_str();
        let _state = IsolatedState::with_env(&[
            ("PATH", &ssh_path),
            ("THEGN_TEST_REMOTE_HOME", home_for_env),
        ]);
        let remote = home.join("thegn-worktrees/app/feat-0123abcd");
        std::fs::create_dir_all(&remote).unwrap();
        let transport = crate::ssh_seed::SshSeed::new(thegn_core::remote::SshTarget::plain(
            "127.0.0.1".into(),
            22,
            false,
        ));

        assert_eq!(
            transport.remove_worktree(remote.to_str().unwrap()).unwrap(),
            crate::ssh_seed::WorktreeRemoval::Removed
        );
        assert!(!remote.exists());
        assert_eq!(
            transport
                .remove_worktree("/thegn-worktrees/app/feat-0123abcd")
                .unwrap(),
            crate::ssh_seed::WorktreeRemoval::NotSeeded
        );
    }

    #[test]
    fn pull_back_script_counts_dirty_paths() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("sandbox");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "lane"]);
        git(&repo, &["config", "user.name", "Dirty Test"]);
        git(&repo, &["config", "user.email", "dirty@example.invalid"]);
        std::fs::write(repo.join("tracked.txt"), "clean\n").unwrap();
        git(&repo, &["add", "tracked.txt"]);
        git(&repo, &["commit", "-q", "-m", "first"]);
        let tip = branch_tip(&repo, "lane").unwrap();
        std::fs::write(repo.join("tracked.txt"), "edited\n").unwrap();
        std::fs::write(repo.join("new.txt"), "untracked\n").unwrap();

        let out_path = root.path().join("pull.bundle");
        let markers = thegn_core::syncstate::parse_pull_markers(&sh(
            &thegn_core::syncstate::pull_back_script(
                repo.to_str().unwrap(),
                &tip,
                out_path.to_str().unwrap(),
            ),
        ))
        .unwrap();
        assert_eq!(markers.dirty, Some(2));
        assert_eq!(markers.bundle_bytes, None);
    }

    #[test]
    fn bundle_seed_and_pull_round_trip_in_a_git_worktree() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        let host = root.path().join("host worktree");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "Seed Test"]);
        git(&repo, &["config", "user.email", "seed@example.invalid"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(&repo, &["add", "a.txt"]);
        git(&repo, &["commit", "-q", "-m", "first"]);
        let host_path = host.to_string_lossy().into_owned();
        git(&repo, &["worktree", "add", "-q", "-b", "lane", &host_path]);
        let tip = branch_tip(&host, "lane").unwrap();

        // Seed the isolated worktree into a provider-shaped sandbox using the
        // same bundle transport and shell script as the Sprites provisioner.
        let vm = root.path().join("sprite worktree");
        seed_from_bundle_with(
            &LocalSeedTransport,
            host.to_str().unwrap(),
            vm.to_str().unwrap(),
            "lane",
        )
        .unwrap();
        assert_eq!(git(&vm, &["rev-parse", "HEAD"]), tip);
        assert_eq!(git(&vm, &["symbolic-ref", "--short", "HEAD"]), "lane");
        assert_eq!(git(&vm, &["remote"]), "", "the bundle origin is removed");
        assert_eq!(std::fs::read_to_string(vm.join("a.txt")).unwrap(), "one\n");
        // Seeding an already provisioned sandbox is idempotent.
        seed_from_bundle_with(
            &LocalSeedTransport,
            host.to_str().unwrap(),
            vm.to_str().unwrap(),
            "lane",
        )
        .unwrap();
        assert_eq!(git(&vm, &["rev-parse", "HEAD"]), tip);

        // No sandbox commits means the pull script emits no bundle.
        let out_path = root.path().join("pull.bundle");
        let pull_script = thegn_core::syncstate::pull_back_script(
            vm.to_str().unwrap(),
            &tip,
            out_path.to_str().unwrap(),
        );
        let markers = thegn_core::syncstate::parse_pull_markers(&sh(&pull_script)).unwrap();
        assert_eq!(markers.bundle_bytes, None);

        // Simulate the agent's commit inside its Sprites worktree.
        git(&vm, &["config", "user.name", "Lane Agent"]);
        git(&vm, &["config", "user.email", "agent@example.invalid"]);
        std::fs::write(vm.join("a.txt"), "agent result\n").unwrap();
        git(&vm, &["commit", "-q", "-am", "agent result"]);
        let vm_head = git(&vm, &["rev-parse", "HEAD"]);

        // The sandbox's pull script creates the same bundle the provider file
        // API returns; apply it through the production fast-forward path.
        let markers = thegn_core::syncstate::parse_pull_markers(&sh(&pull_script)).unwrap();
        assert_eq!(markers.head, vm_head);
        let size = markers.bundle_bytes.expect("a bundle");
        assert_eq!(std::fs::metadata(&out_path).unwrap().len(), size);

        let outcome = apply_pulled_bundle(&host, "lane", &tip, &out_path, &vm_head).unwrap();
        assert_eq!(
            outcome,
            PullOutcome::FastForwarded {
                from: tip.clone(),
                to: vm_head.clone(),
                commits: 1
            }
        );
        assert_eq!(git(&host, &["rev-parse", "refs/heads/lane"]), vm_head);
        assert_eq!(
            std::fs::read_to_string(host.join("a.txt")).unwrap(),
            "agent result\n",
            "the checkout moved with the branch"
        );
        assert_eq!(
            git(&host, &["for-each-ref", PULL_REF_PREFIX]),
            "",
            "the scratch ref is dropped after a fast-forward"
        );
    }

    #[test]
    fn pull_back_keeps_a_diverged_head_in_the_scratch_ref() {
        let root = tempfile::tempdir().unwrap();
        let host = root.path().join("wt");
        std::fs::create_dir_all(&host).unwrap();
        git(&host, &["init", "-q", "-b", "lane"]);
        git(&host, &["config", "user.name", "Seed Test"]);
        git(&host, &["config", "user.email", "seed@example.invalid"]);
        std::fs::write(host.join("a.txt"), "one\n").unwrap();
        git(&host, &["add", "a.txt"]);
        git(&host, &["commit", "-q", "-m", "first"]);
        let base = branch_tip(&host, "lane").unwrap();
        let stage = root.path().join("stage");
        std::fs::create_dir_all(&stage).unwrap();
        let staged = stage.join("seed.bundle");
        bundle_branch(&host, "lane", None, &staged).unwrap();
        let vm = root.path().join("vm");
        sh(&thegn_core::syncstate::bundle_seed_script(
            vm.to_str().unwrap(),
            staged.to_str().unwrap(),
            "lane",
            &base,
        ));
        git(&vm, &["config", "user.name", "Seed Test"]);
        git(&vm, &["config", "user.email", "seed@example.invalid"]);
        std::fs::write(vm.join("b.txt"), "vm\n").unwrap();
        git(&vm, &["add", "b.txt"]);
        git(&vm, &["commit", "-q", "-m", "vm side"]);
        // The host moves on independently.
        std::fs::write(host.join("c.txt"), "host\n").unwrap();
        git(&host, &["add", "c.txt"]);
        git(&host, &["commit", "-q", "-m", "host side"]);
        let host_tip = branch_tip(&host, "lane").unwrap();

        let out_path = root.path().join("pull.bundle");
        let markers = thegn_core::syncstate::parse_pull_markers(&sh(
            &thegn_core::syncstate::pull_back_script(
                vm.to_str().unwrap(),
                &host_tip,
                out_path.to_str().unwrap(),
            ),
        ))
        .unwrap();
        assert!(markers.bundle_bytes.is_some(), "full-bundle fallback");
        let outcome =
            apply_pulled_bundle(&host, "lane", &host_tip, &out_path, &markers.head).unwrap();
        let kept = pull_ref_for(&host);
        assert_eq!(
            outcome,
            PullOutcome::Diverged {
                kept_ref: kept.clone(),
                vm_head: markers.head.clone()
            }
        );
        assert_eq!(git(&host, &["rev-parse", "refs/heads/lane"]), host_tip);
        assert_eq!(git(&host, &["rev-parse", &kept]), markers.head);
    }

    // ---- b162: pull lock + pull_before_land ---------------------------------

    #[test]
    fn land_binding_table() {
        let calls = std::cell::Cell::new(0);
        let mut listed = || {
            calls.set(calls.get() + 1);
            Some(false)
        };
        assert_eq!(land_binding(true, None, false, &mut listed), Ok(true));
        assert_eq!(calls.get(), 0);

        assert_eq!(land_binding(false, None, false, &mut listed), Ok(false));
        assert_eq!(calls.get(), 0);

        assert_eq!(
            land_binding(false, Some("tg-rd-x-sandbox"), true, &mut listed),
            Ok(true)
        );
        assert_eq!(calls.get(), 0);

        let mut present = || Some(true);
        assert_eq!(
            land_binding(false, Some("tg-rd-x-sandbox"), false, &mut present),
            Ok(true)
        );
        let mut absent = || Some(false);
        assert_eq!(
            land_binding(false, Some("tg-rd-x-sandbox"), false, &mut absent),
            Ok(false)
        );
        let mut unreachable = || None;
        let error =
            land_binding(false, Some("tg-rd-x-sandbox"), false, &mut unreachable).unwrap_err();
        assert!(error.contains("tg-rd-x-sandbox"), "{error}");
        assert!(error.contains("land refused"), "{error}");
    }

    #[test]
    fn headless_provider_worktree_is_a_provider_for_land() {
        use thegn_core::config::{Config, EnvConfig, EnvProviderConfig, PlacementMode};
        use thegn_core::db::Db;
        use thegn_core::store::WorkspaceStore;

        let _state = IsolatedState::new();
        let parent = tempfile::tempdir().unwrap();
        let repo = parent.path().join("repo");
        let worktree = parent.path().join("wt");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "Land Test"]);
        git(&repo, &["config", "user.email", "land@example.invalid"]);
        std::fs::write(repo.join("seed.txt"), "seed\n").unwrap();
        git(&repo, &["add", "seed.txt"]);
        git(&repo, &["commit", "-q", "-m", "seed"]);
        let worktree_s = worktree.to_string_lossy().into_owned();
        git(
            &repo,
            &["worktree", "add", "-q", "-b", "tg/rd-x", &worktree_s],
        );

        let root_s = repo.to_string_lossy().into_owned();
        let db = Db::open().unwrap();
        db.put_worktree("repo/rd-x", &root_s, &worktree_s, "tg/rd-x", None, None)
            .unwrap();
        db.put_workspace(&root_s, "repo", "repo").unwrap();
        db.set_workspace_env(&root_s, "sprites").unwrap();

        let mut cfg = Config::default();
        cfg.env.insert(
            "sprites".into(),
            EnvConfig {
                placement: PlacementMode::Provider,
                provider: EnvProviderConfig {
                    api_version: None,
                    provider: "sprites".into(),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let name =
            crate::provider_factory::provider_sandbox_name_checked(&cfg, &worktree_s, "sprites")
                .unwrap()
                .unwrap();
        assert_eq!(
            super::bound_offline(&cfg, &worktree_s).unwrap(),
            super::OfflineBinding::Bound {
                sandbox: name.clone()
            }
        );
        crate::provider_workdir::mark_provisioned(&name);
        assert!(
            super::LivePreLand { cfg: &cfg }
                .is_provider(&worktree_s)
                .unwrap()
        );

        crate::provider_workdir::clear_provisioned(&name);
        cfg.env.get_mut("sprites").unwrap().placement = PlacementMode::Local;
        assert!(
            !super::LivePreLand { cfg: &cfg }
                .is_provider(&worktree_s)
                .unwrap()
        );
        assert_eq!(
            super::bound_offline(&cfg, &worktree_s).unwrap(),
            super::OfflineBinding::Unbound
        );

        let recorded = thegn_core::remote::GitLoc::provider_db_string(
            &["sprite".into(), "exec".into()],
            "/workspace",
        );
        db.put_worktree(
            "repo/rd-x",
            &root_s,
            &worktree_s,
            "tg/rd-x",
            Some(&recorded),
            None,
        )
        .unwrap();
        assert_eq!(
            super::bound_offline(&cfg, &worktree_s).unwrap(),
            super::OfflineBinding::BoundUnknown
        );
    }

    struct FakePreLand {
        provider: bool,
        binding_error: bool,
        pull: std::cell::RefCell<Option<anyhow::Result<Option<PullReport>>>>,
        dirty: Option<u64>,
        listed: Option<bool>,
        pulls: std::cell::Cell<usize>,
    }

    impl FakePreLand {
        fn new(
            provider: bool,
            pull: anyhow::Result<Option<PullReport>>,
            listed: Option<bool>,
        ) -> Self {
            FakePreLand {
                provider,
                binding_error: false,
                pull: std::cell::RefCell::new(Some(pull)),
                dirty: Some(0),
                listed,
                pulls: std::cell::Cell::new(0),
            }
        }
    }

    impl super::PreLandOps for FakePreLand {
        fn is_provider(&self, _worktree: &str) -> anyhow::Result<bool> {
            if self.binding_error {
                anyhow::bail!("binding lookup failed")
            }
            Ok(self.provider)
        }
        fn pull(&self, _worktree: &str) -> anyhow::Result<Option<PullReport>> {
            self.pulls.set(self.pulls.get() + 1);
            self.pull.borrow_mut().take().expect("pulled once")
        }
        fn pull_counted(&self, _worktree: &str) -> anyhow::Result<Option<super::CountedPull>> {
            self.pulls.set(self.pulls.get() + 1);
            self.pull
                .borrow_mut()
                .take()
                .expect("pulled once")
                .map(|report| report.map(|report| (report, self.dirty)))
        }
        fn sandbox_listed(&self, _worktree: &str) -> Option<bool> {
            self.listed
        }
    }

    fn report(outcome: PullOutcome) -> PullReport {
        PullReport {
            branch: "tg/lane".into(),
            outcome,
            push: None,
        }
    }

    #[test]
    fn pull_before_land_table() {
        use super::{PreLand, pull_before_land_with};
        let wt = "/wt/pre-land";

        // Not a provider worktree: nothing is pulled.
        let fake = FakePreLand::new(false, Ok(None), None);
        assert_eq!(
            pull_before_land_with(&fake, wt).unwrap(),
            PreLand::NotProvider
        );
        assert_eq!(fake.pulls.get(), 0);

        // Up to date / fast-forwarded / no pull due: Ready.
        let up = report(PullOutcome::UpToDate);
        let fake = FakePreLand::new(true, Ok(Some(up.clone())), None);
        assert_eq!(
            pull_before_land_with(&fake, wt).unwrap(),
            PreLand::Ready { report: Some(up) }
        );
        let ff = report(PullOutcome::FastForwarded {
            from: "a".repeat(40),
            to: "b".repeat(40),
            commits: 2,
        });
        let fake = FakePreLand::new(true, Ok(Some(ff.clone())), None);
        assert_eq!(
            pull_before_land_with(&fake, wt).unwrap(),
            PreLand::Ready { report: Some(ff) }
        );
        let fake = FakePreLand::new(true, Ok(None), None);
        assert_eq!(
            pull_before_land_with(&fake, wt).unwrap(),
            PreLand::Ready { report: None }
        );

        // Diverged / local-dirty: refused, naming the kept ref.
        let kept = format!("{PULL_REF_PREFIX}abc");
        for outcome in [
            PullOutcome::Diverged {
                kept_ref: kept.clone(),
                vm_head: "c".repeat(40),
            },
            PullOutcome::LocalDirty {
                kept_ref: kept.clone(),
            },
        ] {
            let fake = FakePreLand::new(true, Ok(Some(report(outcome))), Some(true));
            let PreLand::Refused(message) = pull_before_land_with(&fake, wt).unwrap() else {
                panic!("a kept sandbox head must refuse the land");
            };
            assert!(message.contains(&kept), "{message}");
            assert!(
                message.ends_with(" ; land refused: merge the kept ref first"),
                "{message}"
            );
        }

        // A failed pull whose sandbox a complete listing lacks: gone.
        let fake = FakePreLand::new(true, Err(anyhow::anyhow!("404 not found")), Some(false));
        assert_eq!(
            pull_before_land_with(&fake, wt).unwrap(),
            PreLand::SandboxGone
        );

        // Any other failure (listed, or absence unprovable) stays an error.
        for listed in [Some(true), None] {
            let fake = FakePreLand::new(true, Err(anyhow::anyhow!("exec timed out")), listed);
            let error = pull_before_land_with(&fake, wt).unwrap_err();
            assert!(format!("{error:#}").contains("exec timed out"), "{error:#}");
        }
    }

    #[test]
    fn pull_before_destroy_table() {
        use super::{BeforeDestroy, pull_before_destroy_with};
        let wt = "/wt/pre-destroy";

        let fake = FakePreLand::new(false, Ok(None), None);
        assert_eq!(
            pull_before_destroy_with(&fake, wt).unwrap(),
            BeforeDestroy::NotBound
        );
        assert_eq!(fake.pulls.get(), 0);

        let absent_headless = FakePreLand::new(false, Ok(None), Some(false));
        assert_eq!(
            pull_before_destroy_with(&absent_headless, wt).unwrap(),
            BeforeDestroy::Gone
        );
        assert_eq!(absent_headless.pulls.get(), 0);

        // THE-3077: a skipped pull only counts as pulled when the sandbox is
        // listed; an unknown listing is uncertain, not a clean pull.
        let fake = FakePreLand::new(true, Ok(None), Some(true));
        assert_eq!(
            pull_before_destroy_with(&fake, wt).unwrap(),
            BeforeDestroy::Pulled {
                report: None,
                sandbox_dirty: None,
            }
        );
        let unlisted = FakePreLand::new(true, Ok(None), None);
        assert!(matches!(
            pull_before_destroy_with(&unlisted, wt),
            Ok(BeforeDestroy::Uncertain(reason)) if reason.contains("read-only git policy")
        ));

        let mut fake = FakePreLand::new(true, Ok(Some(report(PullOutcome::UpToDate))), None);
        fake.dirty = Some(2);
        let pulled = report(PullOutcome::UpToDate);
        assert_eq!(
            pull_before_destroy_with(&fake, wt).unwrap(),
            BeforeDestroy::Pulled {
                report: Some(pulled),
                sandbox_dirty: Some(2),
            }
        );

        let fake = FakePreLand::new(true, Err(anyhow::anyhow!("404 not found")), Some(false));
        assert_eq!(
            pull_before_destroy_with(&fake, wt).unwrap(),
            BeforeDestroy::Gone
        );
        let listed = FakePreLand::new(true, Err(anyhow::anyhow!("exec timed out")), Some(true));
        let error = pull_before_destroy_with(&listed, wt).unwrap_err();
        assert!(format!("{error:#}").contains("from its sandbox"));

        let ambiguous = FakePreLand::new(true, Err(anyhow::anyhow!("exec timed out")), None);
        assert!(matches!(
            pull_before_destroy_with(&ambiguous, wt),
            Ok(BeforeDestroy::Uncertain(reason)) if reason.contains("could not prove")
        ));

        let mut unknown_binding = FakePreLand::new(true, Ok(None), None);
        unknown_binding.binding_error = true;
        assert!(matches!(
            pull_before_destroy_with(&unknown_binding, wt),
            Ok(BeforeDestroy::Uncertain(reason)) if reason.contains("binding lookup failed")
        ));
    }

    #[test]
    fn destroy_guard_table() {
        use super::{BeforeDestroy, destroy_guard};
        let clean = report(PullOutcome::FastForwarded {
            from: "a".repeat(40),
            to: "b".repeat(40),
            commits: 1,
        });
        for forced in [false, true] {
            let notes = destroy_guard(Ok(BeforeDestroy::NotBound), "tg-box", forced).unwrap();
            assert!(notes.is_empty());
        }
        let notes = destroy_guard(Ok(BeforeDestroy::Gone), "tg-box", false).unwrap();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].text.contains("already gone"));
        let notes = destroy_guard(
            Ok(BeforeDestroy::Pulled {
                report: None,
                sandbox_dirty: None,
            }),
            "tg-box",
            false,
        )
        .unwrap_err();
        assert!(notes.contains("read-only git policy"), "{notes}");
        let notes = destroy_guard(
            Ok(BeforeDestroy::Pulled {
                report: None,
                sandbox_dirty: None,
            }),
            "tg-box",
            true,
        )
        .unwrap();
        assert!(notes[0].warn);
        assert!(notes[0].text.contains("cleanliness is unknown"));

        let notes = destroy_guard(
            Ok(BeforeDestroy::Pulled {
                report: None,
                sandbox_dirty: Some(2),
            }),
            "tg-box",
            false,
        )
        .unwrap_err();
        assert!(notes.contains("read-only git policy"), "{notes}");

        let notes = destroy_guard(
            Ok(BeforeDestroy::Pulled {
                report: Some(clean.clone()),
                sandbox_dirty: Some(0),
            }),
            "tg-box",
            false,
        )
        .unwrap();
        assert!(notes[0].text.contains("pulled tg/lane:"));

        let diverged = report(PullOutcome::Diverged {
            kept_ref: "refs/thegn/pull/tg-box".into(),
            vm_head: "c".repeat(40),
        });
        let refusal = destroy_guard(
            Ok(BeforeDestroy::Pulled {
                report: Some(diverged.clone()),
                sandbox_dirty: Some(0),
            }),
            "tg-box",
            false,
        )
        .unwrap_err();
        assert!(refusal.contains("nothing was destroyed"), "{refusal}");
        let notes = destroy_guard(
            Ok(BeforeDestroy::Pulled {
                report: Some(diverged),
                sandbox_dirty: Some(0),
            }),
            "tg-box",
            true,
        )
        .unwrap();
        assert!(
            notes
                .iter()
                .any(|note| note.warn && note.text.contains("kept ref"))
        );

        for dirty in [Some(2), None] {
            let refusal = destroy_guard(
                Ok(BeforeDestroy::Pulled {
                    report: Some(clean.clone()),
                    sandbox_dirty: dirty,
                }),
                "tg-box",
                false,
            )
            .unwrap_err();
            assert!(refusal.contains("nothing was destroyed"), "{refusal}");
            let notes = destroy_guard(
                Ok(BeforeDestroy::Pulled {
                    report: Some(clean.clone()),
                    sandbox_dirty: dirty,
                }),
                "tg-box",
                true,
            )
            .unwrap();
            assert!(
                notes
                    .iter()
                    .any(|note| note.warn && note.text.contains("lost"))
            );
        }

        let error = destroy_guard(
            Err::<BeforeDestroy, _>(anyhow::anyhow!("provider unavailable")),
            "tg-box",
            false,
        )
        .unwrap_err();
        assert!(error.contains("nothing was destroyed"), "{error}");
        let notes =
            destroy_guard(Err(anyhow::anyhow!("provider unavailable")), "tg-box", true).unwrap();
        assert!(notes[0].warn && notes[0].text.contains("lost"));

        let uncertain = destroy_guard(
            Ok(BeforeDestroy::Uncertain(
                "provider listing unavailable".into(),
            )),
            "tg-box",
            false,
        )
        .unwrap_err();
        assert!(uncertain.contains("identity or presence is uncertain"));
        let forced_uncertain = destroy_guard(
            Ok(BeforeDestroy::Uncertain(
                "provider listing unavailable".into(),
            )),
            "tg-box",
            true,
        )
        .unwrap();
        assert!(forced_uncertain[0].warn);
    }

    #[test]
    fn read_only_bound_sandbox_uses_inventory_to_prove_absence() {
        let worktree = "/wt/read-only";
        let absent = FakePreLand::new(true, Ok(None), Some(false));
        assert_eq!(
            pull_before_destroy_with(&absent, worktree).unwrap(),
            BeforeDestroy::Gone
        );

        let unknown = FakePreLand::new(true, Ok(None), None);
        assert!(matches!(
            pull_before_destroy_with(&unknown, worktree),
            Ok(BeforeDestroy::Uncertain(reason)) if reason.contains("read-only git policy")
        ));
    }

    #[test]
    fn yes_refuses_failed_pull_but_discard_sandbox_authorizes_destroy() {
        use super::{destroy_guard, pull_before_destroy_with};
        let worktree = "/wt/failed-pull";
        let yes_only = FakePreLand::new(
            true,
            Err(anyhow::anyhow!("provider unavailable")),
            Some(true),
        );
        let refusal = destroy_guard(
            pull_before_destroy_with(&yes_only, worktree),
            "sandbox-yes-only",
            false,
        )
        .unwrap_err();
        assert!(refusal.contains("nothing was destroyed"), "{refusal}");
        assert!(refusal.contains("sandbox-yes-only"), "{refusal}");

        let discard = FakePreLand::new(
            true,
            Err(anyhow::anyhow!("provider unavailable")),
            Some(true),
        );
        let notes = destroy_guard(
            pull_before_destroy_with(&discard, worktree),
            "sandbox-discard",
            true,
        )
        .unwrap();
        assert!(
            notes
                .iter()
                .any(|note| note.warn && note.text.contains("lost"))
        );
    }

    #[test]
    fn restore_guard_uses_restore_wording() {
        use super::{BeforeDestroy, restore_guard};
        let dirty = || {
            Ok(BeforeDestroy::Pulled {
                report: None,
                sandbox_dirty: Some(2),
            })
        };
        let refusal = restore_guard(dirty(), "tg-box", false).unwrap_err();
        assert!(refusal.contains("nothing was restored"), "{refusal}");
        assert!(refusal.contains("env restore --force"), "{refusal}");
        assert!(!refusal.contains("destroy"), "{refusal}");
        let notes = restore_guard(dirty(), "tg-box", true).unwrap();
        assert!(notes[0].warn && notes[0].text.contains("lost in the restore"));
    }

    #[test]
    fn not_found_sandbox_is_reported_as_already_gone() {
        use super::{BeforeDestroy, destroy_guard};
        let notes = destroy_guard(Ok(BeforeDestroy::Gone), "sandbox-gone", false).unwrap();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].text.contains("already gone"), "{}", notes[0].text);
        assert!(
            notes[0].text.contains("nothing was lost"),
            "{}",
            notes[0].text
        );
    }

    #[test]
    fn sandbox_absence_needs_a_complete_listing() {
        use super::sandbox_in_inventory;
        use thegn_svc::provider::{InventoryReport, SandboxInfo};
        let complete = InventoryReport::Complete(vec![
            SandboxInfo::id_only("tg-a"),
            SandboxInfo {
                id: "machine-1".into(),
                name: Some("tg-b".into()),
                ..SandboxInfo::default()
            },
        ]);
        assert_eq!(sandbox_in_inventory(&complete, "tg-a"), Some(true));
        assert_eq!(sandbox_in_inventory(&complete, "tg-b"), Some(true));
        assert_eq!(sandbox_in_inventory(&complete, "tg-c"), Some(false));
        let partial = InventoryReport::Partial {
            rows: vec![SandboxInfo::id_only("tg-a")],
            reason: "page 2 failed".into(),
        };
        assert_eq!(sandbox_in_inventory(&partial, "tg-a"), Some(true));
        assert_eq!(sandbox_in_inventory(&partial, "tg-c"), None);
    }

    #[test]
    fn pull_lock_waits_for_the_holder_then_succeeds() {
        use super::pull_lock_in;
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir().unwrap();
        let wt = "/wt/pull-lock-wait";
        let first = pull_lock_in(dir.path(), wt, Duration::from_secs(5)).expect("first lock");
        let path = dir.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        let started = Instant::now();
        let waiter = std::thread::spawn(move || {
            let lock = pull_lock_in(&path, wt, Duration::from_secs(30));
            tx.send(()).unwrap();
            (lock.map(drop), started.elapsed())
        });
        // The second caller is still waiting while the first holds the lock.
        assert!(
            rx.recv_timeout(Duration::from_millis(400)).is_err(),
            "the second pull must wait for the first"
        );
        drop(first);
        let (result, waited) = waiter.join().unwrap();
        result.expect("the second pull gets the lock once the first drops it");
        assert!(waited >= Duration::from_millis(400), "{waited:?}");
        // Another worktree never contends.
        let _other = pull_lock_in(dir.path(), "/wt/pull-lock-other", Duration::ZERO).unwrap();
    }

    #[test]
    fn pull_lock_times_out_with_the_message() {
        use super::{pull_lock_in, pull_lock_path_in};
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let wt = "/wt/pull-lock-timeout";
        let _held = pull_lock_in(dir.path(), wt, Duration::ZERO).expect("first lock");
        let error = std::thread::scope(|scope| {
            scope
                .spawn(|| pull_lock_in(dir.path(), wt, Duration::from_millis(200)))
                .join()
                .unwrap()
        })
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("another pull of /wt/pull-lock-timeout is running"),
            "{error:#}"
        );
        let name = pull_lock_path_in(dir.path(), wt);
        let name = name.file_name().unwrap().to_str().unwrap();
        assert!(
            name.starts_with("pull-") && name.ends_with(".lock"),
            "{name}"
        );
        assert_eq!(name.len(), "pull-".len() + 12 + ".lock".len(), "{name}");
    }
}
