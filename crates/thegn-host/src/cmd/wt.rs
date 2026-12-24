//! `thegn wt` — the worktree noun-verb namespace.
//!
//! Worktrees are thegn's core noun; this namespace gives them the same
//! grammar every other noun (`pr`, `env`, `host`, …) already has, plus the
//! headless lifecycle (`new`/`rm`) the TUI wizard owns interactively. The
//! legacy bare verbs (`list`, `diff`, `disk`, `clean`) stay functional as
//! hidden top-level commands; both spellings share these arg structs and
//! dispatch to the same functions, so they cannot drift.

use anyhow::{Context, Result};
use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::remote::GitLoc;
use thegn_core::store::WorkspaceStore;
use thegn_core::{msg, outln, worktree};

/// Args shared by `diff` and `wt diff`.
#[derive(clap::Args, Clone)]
pub struct DiffArgs {
    #[command(flatten)]
    pub target: super::target::WorktreeFlag,
    /// Diff against this base ref (default: the repo's default branch).
    #[arg(long)]
    pub base: Option<String>,
    /// Summary (--stat) only.
    #[arg(long)]
    pub stat: bool,
    /// Limit the output to a single file.
    #[arg(long)]
    pub file: Option<String>,
    /// Render structurally (difftastic) instead of the internal unified view.
    /// A read-only view — never fed to `git apply`. Falls back to the internal
    /// highlighter with a notice when difft is unavailable.
    #[arg(long)]
    pub structural: bool,
}

/// Args shared by `disk` and `wt disk`.
#[derive(clap::Args, Clone)]
pub struct DiskArgs {
    /// Scan only this worktree (defaults to all known worktrees).
    #[arg(long)]
    pub worktree: Option<String>,
    /// Scan every known worktree (the default when no `--worktree` is given).
    #[arg(long, conflicts_with = "lanes")]
    pub all: bool,
    /// Emit one JSON array instead of the human table (`--lanes` emits one
    /// object instead).
    #[arg(long)]
    pub json: bool,
    /// Inventory this checkout's `target/lanes/` build lanes instead of
    /// worktrees: bytes, build output, verified owner, activity, and whether
    /// each lane's output is safe to reclaim. Without `--apply` it is a dry run.
    #[arg(long)]
    pub lanes: bool,
    /// Reclaim the build output of lanes the inventory still proves are
    /// inactive, verified and unlocked. Requires `--lanes`; each candidate is
    /// re-checked immediately before removal.
    #[arg(long, requires = "lanes")]
    pub apply: bool,
}

/// Args shared by `clean` and `wt clean`.
#[derive(clap::Args, Clone)]
pub struct CleanArgs {
    /// Clean this worktree (defaults to the current one).
    #[arg(long)]
    pub worktree: Option<String>,
    /// Clean every known worktree (except the active one).
    #[arg(long)]
    pub all: bool,
    /// Skip the confirmation prompt.
    #[arg(long)]
    pub force: bool,
}

/// Args shared by `list` and `wt list`.
#[derive(clap::Args, Clone)]
pub struct ListArgs {
    /// Emit one JSON array instead of the human table.
    #[arg(long)]
    pub json: bool,
}

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// List managed worktrees, reconciled against git.
    List(ListArgs),
    /// Create a worktree headlessly (no sandbox prep — the compositor
    /// prepares lazily on first open). Prints the new worktree's absolute
    /// path as its only plain output, so `cd $(thegn wt new x)` works.
    #[command(
        group(
            clap::ArgGroup::new("name_or_batch")
                .args(["name", "batch"])
                .multiple(true)
        )
    )]
    #[group(skip)]
    New {
        /// Branch-name tail (the configured prefix + numbering scheme are
        /// applied, unless `--exact-branch` uses it verbatim and requires it);
        /// omitted = a generated candidate name. Required with `--program`
        /// (the feature's linked branch name). Use `--batch` to create many
        /// lanes from a file.
        name: Option<String>,
        /// Create one lane per non-comment line in this file.
        #[arg(
            long,
            value_name = "FILE",
            conflicts_with_all = ["name", "from_issue", "program", "repos"]
        )]
        batch: Option<String>,
        /// Repo to create in (default: resolved from cwd / $THEGN_WORKTREE).
        #[arg(long)]
        repo: Option<String>,
        /// Base ref (default: the configured/auto-resolved base branch).
        #[arg(long)]
        base: Option<String>,
        /// Pin a named execution env (`[env.<name>]`) for the new worktree.
        #[arg(long)]
        env: Option<String>,
        /// Pin the per-worktree sandbox profile (`standard` or `sealed`).
        #[arg(long = "isolation", id = "isolation")]
        profile: Option<String>,
        /// Create the feature across a program's member repos: one resolved
        /// branch name + a worktree in each member (see `thegn program`).
        #[arg(long, visible_alias = "project")]
        program: Option<String>,
        /// With `--program`, restrict to a comma-separated subset of member
        /// repos (by name), e.g. `--repos api,web`.
        #[arg(long)]
        repos: Option<String>,
        /// Emit the created worktree(s) as one JSON object.
        /// Create from a tracker issue id (`"<provider>:<key>"`): derive the
        /// branch from the issue's hint and link the issue to the worktree —
        /// the headless twin of the panel's `s`/`D` keys (THE-57).
        #[arg(long, conflicts_with = "exact_branch")]
        from_issue: Option<String>,
        /// Select a named tracker account when the issue id matches multiple accounts.
        #[arg(long, requires = "from_issue", conflicts_with_all = ["batch", "program"])]
        account: Option<String>,
        /// Use `name` verbatim as the full branch name, skipping the configured
        /// prefix and numbering scheme. Refuses an invalid ref name or a branch
        /// that already exists.
        #[arg(long, requires = "name_or_batch", conflicts_with = "program")]
        exact_branch: bool,
        /// Emit the created worktree as one JSON object.
        #[arg(long)]
        json: bool,
        /// File the new worktree into this repo-scoped sidebar folder.
        #[arg(long)]
        folder: Option<String>,
    },
    /// File a worktree into a repo-scoped sidebar folder (or clear it).
    Folder {
        /// Worktree path (or a directory inside it).
        worktree: String,
        /// Folder name; an existing folder is matched case-insensitively.
        name: Option<String>,
        /// Remove the worktree from its folder without deleting the folder.
        #[arg(long, conflicts_with = "name")]
        clear: bool,
    },
    /// Remove a worktree: provider/sandbox teardown, `git worktree remove`,
    /// DB cleanup (teardown can take a while on slow container runtimes).
    Rm {
        /// Worktree path or branch name.
        target: String,
        /// Also delete the branch (`git branch -D`).
        #[arg(long)]
        delete_branch: bool,
        /// Skip the confirmation prompt only. A provider sandbox is kept if its pull fails.
        #[arg(short = 'y', long, conflicts_with = "force")]
        yes: bool,
        /// Allow destroying a provider sandbox when its pull fails or it has uncommitted changes.
        #[arg(long)]
        discard_sandbox: bool,
        /// Allow discarding uncommitted and untracked files in the local checkout.
        #[arg(long)]
        discard_changes: bool,
        /// Deprecated: same as --yes --discard-sandbox --discard-changes.
        #[arg(long)]
        force: bool,
    },
    /// Emit a syntax-highlighted diff of a worktree against its branch point.
    Diff(DiffArgs),
    /// Report per-worktree disk usage (checkout + reclaimable `target/`), or
    /// inventory one checkout's build lanes with `--lanes`.
    Disk(DiskArgs),
    /// Reclaim a worktree's `target/` build artifacts (keeps the checkout).
    Clean(CleanArgs),
    /// Remove merged, clean, idle lane worktrees and their branches. Dry run
    /// unless `--apply`; requires `--merged`.
    Prune(super::wt_prune::PruneArgs),
    /// Re-register a worktree you closed: clears its close record and adds it back to the sidebar without starting a pane.
    Reopen {
        /// Worktree path (a linked worktree of a registered repo).
        path: String,
    },
    /// Record this thegn instance as the owner of its worktrees, so another
    /// instance on the same repo never prunes or adopts them. Without a path:
    /// every local worktree in this instance's database that has no owner yet.
    Claim {
        /// Worktree paths to take over, even from another instance.
        paths: Vec<String>,
    },
}

pub fn run(cfg: &Config, action: Action) -> Result<()> {
    run_with_config(cfg, action, &thegn_core::config::Config::path())
}

pub fn run_with_config(cfg: &Config, action: Action, config_path: &std::path::Path) -> Result<()> {
    match action {
        Action::List(a) => super::list::run(cfg, a.json),
        Action::New {
            name,
            batch,
            repo,
            base,
            env,
            profile,
            program,
            repos,
            from_issue,
            account,
            exact_branch,
            json,
            folder,
        } => {
            if profile.is_some() && std::env::var_os("THEGN_SANDBOX").is_some() {
                anyhow::bail!(
                    "worktree isolation profiles are host-owned; wt new cannot set one from inside a sandbox"
                );
            }
            if let Some(batch) = batch {
                return super::wt_batch::run(
                    cfg,
                    &batch,
                    super::wt_batch::BatchOptions {
                        repo,
                        base,
                        env,
                        profile,
                        exact_branch,
                        folder,
                        json,
                    },
                    config_path.parent().unwrap_or(std::path::Path::new("")),
                );
            }
            match program {
                Some(p) => new_batched(cfg, name, &p, repos, base, env, profile, folder, json),
                None => new(
                    cfg,
                    NewOptions {
                        name,
                        repo,
                        base,
                        env,
                        profile,
                        from_issue,
                        account,
                        exact_branch,
                        folder,
                    },
                    json,
                    config_path.parent().unwrap_or(std::path::Path::new("")),
                ),
            }
        }
        Action::Folder {
            worktree,
            name,
            clear,
        } => folder(&worktree, name.as_deref(), clear),
        Action::Rm {
            target,
            delete_branch,
            yes,
            discard_sandbox,
            discard_changes,
            force,
        } => {
            if force {
                tracing::warn!(message = %rm_force_warning());
            }
            let (yes, discard_sandbox, legacy_force, discard_changes) =
                rm_action_policy(yes, discard_sandbox, discard_changes, force);
            rm(
                cfg,
                &target,
                delete_branch,
                yes,
                discard_sandbox,
                discard_changes,
                legacy_force,
            )
        }
        Action::Diff(a) => {
            super::diff::run(cfg, a.target.worktree, a.base, a.stat, a.file, a.structural)
        }
        Action::Disk(a) => {
            if a.lanes {
                super::disk::lanes(a.worktree, a.json, a.apply)
            } else {
                super::disk::disk(cfg, a.worktree, a.all, a.json)
            }
        }
        Action::Clean(a) => super::disk::clean(cfg, a.worktree, a.all, a.force),
        Action::Prune(a) => super::wt_prune::run(cfg, a),
        Action::Reopen { path } => reopen(&path),
        Action::Claim { paths } => claim(cfg, &paths),
    }
}

fn rm_action_policy(
    yes: bool,
    discard_sandbox: bool,
    discard_changes: bool,
    force: bool,
) -> (bool, bool, bool, bool) {
    (
        yes || force,
        discard_sandbox || force,
        force || (yes && discard_sandbox),
        discard_changes || force,
    )
}

fn rm_force_warning() -> &'static str {
    "warning: wt rm --force is deprecated; use --yes --discard-sandbox --discard-changes"
}

/// `wt new` — the TUI wizard's creation pipeline (wizard.rs `run_worker`)
/// minus UI and sandbox prep: name → base → `git worktree add` → DB register.
fn new(cfg: &Config, options: NewOptions, json: bool, config_dir: &std::path::Path) -> Result<()> {
    let (created, filing_error) = new_core(cfg, options, config_dir)?;

    if json {
        super::emit_json(&created)?;
    } else {
        outln!("{}", created.path);
    }
    // The worktree exists and is fully set up; only the folder label failed.
    // Report the path first so a caller still learns where it is, then fail.
    match filing_error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

#[derive(Debug, serde::Serialize)]
pub(crate) struct Created {
    pub(crate) branch: String,
    pub(crate) path: String,
    pub(crate) root: String,
    pub(crate) base: String,
}

pub(crate) struct NewOptions {
    pub(crate) name: Option<String>,
    pub(crate) repo: Option<String>,
    pub(crate) base: Option<String>,
    pub(crate) env: Option<String>,
    pub(crate) profile: Option<String>,
    pub(crate) from_issue: Option<String>,
    pub(crate) account: Option<String>,
    pub(crate) exact_branch: bool,
    pub(crate) folder: Option<String>,
}

/// Non-printing `wt new` core shared by the single-lane and batch paths.
pub(crate) fn new_core(
    cfg: &Config,
    options: NewOptions,
    config_dir: &std::path::Path,
) -> Result<(Created, Option<anyhow::Error>)> {
    let NewOptions {
        name,
        repo,
        base,
        env,
        profile,
        from_issue,
        account,
        exact_branch,
        folder,
    } = options;
    if let Some(env_name) = env.as_deref() {
        thegn_core::identity::validate_path_identity_name(env_name, "execution env name", false)
            .map_err(anyhow::Error::new)?;
    }
    // A blank `--from-issue` is ignored below (no issue is fetched and the
    // positional name is used), so it must not skip the name validation.
    let issue_id = from_issue.filter(|s| !s.trim().is_empty());
    if issue_id.is_none()
        && let Some(raw_name) = name.as_deref()
    {
        thegn_core::identity::validate_path_identity_name(raw_name, "worktree name", true)
            .map_err(anyhow::Error::new)?;
    }
    if let Some(base) = base.as_deref() {
        thegn_core::git_operand::revision(base).map_err(anyhow::Error::new)?;
    }
    let profile = profile
        .as_deref()
        .map(thegn_core::sandbox_pin::parse_pin)
        .transpose()?;
    let folder = folder.as_deref().map(validate_folder_name).transpose()?;
    let start = super::resolve_worktree(repo);
    let Some(root) = thegn_core::repo::main_worktree(&start) else {
        return Err(anyhow::Error::new(super::NotFound(format!(
            "not a git repo: {}",
            start.display()
        ))));
    };

    // `--from-issue` derives the branch from the tracker issue (the same
    // `issue_branch_seed` rule the `D` key and `worktrees.create` use) and links
    // the issue after registration, so the three doors cannot drift. It ignores
    // any positional `name`.
    let issue_resolution = match &issue_id {
        Some(id) => Some(resolve_issue_branch(
            cfg,
            &root,
            id,
            account.as_deref(),
            config_dir,
        )?),
        None => None,
    };
    let issue_branch = issue_resolution.as_ref().map(|(branch, _)| branch.clone());

    // A --env must name a defined environment (or the implicit "default").
    if let Some(e) = env.as_deref()
        && e != "default"
        && !cfg.env.contains_key(e)
    {
        let mut known: Vec<&str> = cfg.env.keys().map(String::as_str).collect();
        known.sort_unstable();
        return Err(anyhow::Error::new(super::NotFound(format!(
            "no [env.{e}] defined (known: default{}{})",
            if known.is_empty() { "" } else { ", " },
            known.join(", ")
        ))));
    }
    refuse_dev_env_on_stable_daemon(cfg, env.as_deref())?;

    let branch = match issue_branch {
        Some(b) => b,
        None if exact_branch => {
            let taken = worktree::BranchSet::load_checked(&root).map_err(anyhow::Error::msg)?;
            exact_branch_name(name.as_deref(), |b| taken.taken(b))?
        }
        None => worktree::branch_name_checked(&root, name.as_deref(), cfg)
            .map_err(anyhow::Error::msg)?,
    };
    thegn_core::git_operand::branch_name(&branch).map_err(anyhow::Error::new)?;
    let base = match base {
        Some(base) => base,
        None => worktree::resolve_base_checked(&root, cfg).map_err(anyhow::Error::msg)?,
    };
    if !base_has_commits(&root, &base)? {
        return Err(crate::public_refusal(format!(
            "'{base}' has no commits yet — make an initial commit first"
        )));
    }

    let db = Db::open()?;
    let (path_s, filing_error) = create_and_register(
        cfg,
        &root,
        &branch,
        &base,
        WorktreeCreateOptions {
            env: env.as_deref(),
            profile,
            folder: folder.as_deref(),
        },
        &db,
    )?;
    let root_s = root.to_string_lossy().into_owned();

    // Link the issue so the tab carries its badge — the same link the `D` key
    // records (best-effort: the worktree is already registered).
    if let Some((_, issue_ref)) = &issue_resolution {
        use thegn_core::store::WorktreeAuxStore;
        // Best-effort cache write; git/forge stays the source of truth.
        let _ = db.link_issue_ref(&path_s, issue_ref);
    }

    Ok((
        Created {
            branch,
            path: path_s,
            root: root_s,
            base,
        },
        filing_error,
    ))
}

/// Whether the stable channel's config clamp drops `[env.<name>]` — the same
/// `Config::clamp_to_channel` the daemon applies at load, run over a copy of
/// just the env table, so the classifier cannot drift from the real clamp.
fn env_dropped_by_channel(cfg: &Config, name: &str, channel: thegn_core::channel::Channel) -> bool {
    let mut probe = Config {
        env: cfg.env.clone(),
        ..Config::default()
    };
    probe.clamp_to_channel(channel);
    cfg.env.contains_key(name) && !probe.env.contains_key(name)
}

/// The THE-2007 refusal decision. `cli_allows`: this CLI's channel keeps the
/// env; `needs_dev`: a stable clamp would drop it; `daemon`: the running
/// daemon's reported channel (`None` = no daemon, a legacy daemon, or a failed
/// probe — the daemon this CLI would spawn inherits its env, so no refusal).
fn dev_env_daemon_refusal(
    env: &str,
    cli_allows: bool,
    needs_dev: bool,
    daemon: Option<&str>,
) -> Result<(), String> {
    if cli_allows && needs_dev && daemon == Some(thegn_core::channel::Channel::Stable.as_str()) {
        return Err(format!(
            "the running daemon is on the stable channel and drops [env.{env}]; restart it with THEGN_CHANNEL=dev (thegn daemon stop, then rerun)"
        ));
    }
    Ok(())
}

/// Refuse `--env <dev-only env>` when the running daemon is on the stable
/// channel: it would strip the env at load and refuse every later session.
/// Probes only an already-running daemon (never spawns) and only for a
/// dev-only env.
pub(crate) fn refuse_dev_env_on_stable_daemon(cfg: &Config, env: Option<&str>) -> Result<()> {
    let Some(e) = env.filter(|e| *e != "default") else {
        return Ok(());
    };
    let current = crate::channel_state::current();
    let cli_allows = cfg.env.contains_key(e) && !env_dropped_by_channel(cfg, e, current);
    let needs_dev = env_dropped_by_channel(cfg, e, thegn_core::channel::Channel::Stable);
    if !(cli_allows && needs_dev) {
        return Ok(());
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let daemon = rt.block_on(async {
        let client = crate::daemon::client::connect_daemon(&cfg.daemon).await?;
        crate::daemon::client::daemon_channel(&client).await
    });
    dev_env_daemon_refusal(e, cli_allows, needs_dev, daemon.as_deref()).map_err(anyhow::Error::msg)
}

/// `--exact-branch`: `name` verbatim as the branch, no prefix/numbering.
/// Unlike the plain-name path (which dedupes with a `-N` suffix), an existing
/// branch is refused rather than attached or renamed.
pub(crate) fn exact_branch_name(
    name: Option<&str>,
    taken: impl Fn(&str) -> bool,
) -> Result<String> {
    let name = name
        .filter(|n| !n.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("--exact-branch requires a branch name"))?;
    thegn_core::git_operand::branch_name(name)?;
    if taken(name) {
        anyhow::bail!(
            "branch '{name}' conflicts with an existing branch; --exact-branch will not attach to it"
        );
    }
    Ok(name.to_string())
}

struct WorktreeCreateOptions<'a> {
    env: Option<&'a str>,
    profile: Option<thegn_core::config::SandboxProfile>,
    folder: Option<&'a str>,
}

/// Create + register one worktree for an ALREADY-resolved branch name and a
/// verified base. Shared by the single-repo `wt new` and the batched `--project`
/// path so both run the identical pipeline (`git worktree add` → seed mq assets
/// → DB register → env pin) and cannot drift. Rolls the speculative checkout
/// back on any failure so a failed create leaves nothing. Returns the created
/// worktree's absolute path plus a HELD folder-filing error: filing is the last
/// step (after the env pin and PostCreate hooks) and a failure there must not
/// skip any setup, so the caller reports the path and then surfaces the error.
/// Everything about filing that can be known up front is checked before the
/// worktree is created (`check_folder_fileable`).
fn create_and_register(
    cfg: &Config,
    root: &std::path::Path,
    branch: &str,
    base: &str,
    options: WorktreeCreateOptions<'_>,
    db: &Db,
) -> Result<(String, Option<anyhow::Error>)> {
    let folder = effective_folder(options.folder, cfg.default_folder.as_deref());
    // An EXPLICIT folder that is going to fail filing for a knowable reason (bad
    // name, removed workspace) must not create anything. A folder that only
    // comes from the configured default is a convenience, never a reason to
    // refuse creation: warn and create the worktree unfiled.
    let (folder, folder_source) = match folder {
        Some((name, FolderSource::Explicit)) => (
            Some(check_folder_fileable(db, &root.to_string_lossy(), name)?),
            FolderSource::Explicit,
        ),
        Some((name, FolderSource::Configured)) => {
            match check_folder_fileable(db, &root.to_string_lossy(), name) {
                Ok(name) => (Some(name), FolderSource::Configured),
                Err(e) => {
                    msg::warn(&format!(
                        "default_folder {name:?} not applied: {e}; creating the worktree unfiled"
                    ));
                    (None, FolderSource::Configured)
                }
            }
        }
        None => (None, FolderSource::Explicit),
    };
    // THE-516: fallible identity resolution — never a basename/slug alias.
    // The slug comes from the caller's OWN handle (`db`), not a second
    // connection: authority must not depend on a duplicate open.
    let path = worktree::allocate_worktree_path(root, branch, cfg)?;
    let workspace = thegn_core::repo::repo_slug_with_checked(db, root)?;
    let pre = crate::worktree_lifecycle::run_event_with_db(
        cfg,
        root,
        &path,
        branch,
        &workspace,
        thegn_core::hooks::HookEvent::PreCreate,
        thegn_core::hooks::HookExecutionMode::User,
        Some(db),
    );
    if pre.blocked() {
        return Err(anyhow::anyhow!(pre.message()));
    }
    worktree::add_checked_with_state(root, branch, base, &path, cfg).map_err(|e| {
        // Roll the speculative checkout back so a failed create leaves nothing.
        let message = crate::worktree_lifecycle::create_failure_after_add(
            e.message.clone(),
            cfg,
            root,
            &path,
            branch,
            &e,
        );
        anyhow::anyhow!(message)
    })?;
    if let Err(e) = crate::git_worktree::initialize(cfg, root, &path, None) {
        msg::warn(&e);
    }
    // Seed the configured skill registry in each harness-native layout. This
    // non-interactive CLI path may do the bounded work synchronously.
    crate::skill_seed::seed_if_enabled(cfg, &path, thegn_core::skills::SeedPhase::Create);

    // Register the row and its env and isolation pins atomically, like the
    // wizard: a lost env pin would silently open the worktree on the ambient
    // env instead of the requested one. A failed pin must leave no row behind
    // before Git rollback frees this deterministic path for a concurrent retry.
    let root_s = root.to_string_lossy().into_owned();
    let path_s = path.to_string_lossy().into_owned();
    let tab = thegn_core::repo::branch_tab(&workspace, branch);
    let registration = db.transaction(|db| {
        db.put_worktree(&tab, &root_s, &path_s, branch, None, None)?;
        // Pin the env only when it differs from the ambient default this
        // worktree would inherit anyway (same rule as the wizard: a matching
        // choice stays NULL for a clean inherit).
        if let Some(e) = options.env
            && e != crate::wizard::ambient_env_name(Some(db), cfg, root)
        {
            db.set_worktree_env(&path_s, e)?;
        }
        if let Some(profile) = options.profile {
            let ambient_env = options
                .env
                .map(str::to_string)
                .unwrap_or_else(|| crate::wizard::ambient_env_name(Some(db), cfg, root));
            let ambient_selection = thegn_core::sandbox_pin::EnvSelection::named(&ambient_env);
            let location = thegn_core::remote::GitLoc::Local(root.to_path_buf());
            let ambient_profile = cfg
                .resolve_env(root, &location, root, &ambient_selection)
                .sandbox
                .profile;
            if profile != ambient_profile {
                db.set_worktree_sandbox_profile(&path_s, Some(profile))?;
            }
        }
        Ok(())
    });
    if let Err(e) = registration {
        let message = match crate::worktree_lifecycle::rollback_remove(cfg, root, &path, branch) {
            Ok(()) => format!("db: {e}"),
            Err(cleanup) => format!("db: {e}; rollback failed: {cleanup}"),
        };
        return Err(anyhow::anyhow!(message));
    }
    // A CLI has no compositor to keep alive, so it waits for post-create
    // completion before printing success and exiting. Warn-only failures are
    // reported by the lifecycle runner but do not roll back a real worktree.
    let post = crate::worktree_lifecycle::run_event_with_db(
        cfg,
        root,
        &path,
        branch,
        &workspace,
        thegn_core::hooks::HookEvent::PostCreate,
        thegn_core::hooks::HookExecutionMode::User,
        Some(db),
    );
    if post.blocked() {
        let mut message = format!("post_create: {}", post.message());
        // The row goes only with the checkout it describes. A failed rollback
        // leaves the checkout, which `wt rm` needs the row and its env pin to
        // tear down; after a successful one, a checkout here belongs to a
        // concurrent retry that took the freed path.
        let keep_row = match crate::worktree_lifecycle::rollback_remove(cfg, root, &path, branch) {
            Ok(()) => has_checkout(&path),
            Err(cleanup) => {
                message.push_str(&format!("; rollback failed: {cleanup}"));
                path.exists()
            }
        };
        if !keep_row && let Err(e) = db.del_worktree(&path_s) {
            message.push_str(&format!("; registry cleanup failed: {e}"));
        }
        return Err(anyhow::anyhow!(message));
    }
    // File last. A filing failure does NOT roll back the worktree: registration
    // failing above leaves it untracked and unusable, so unwinding that is
    // right, but a folder is a sidebar label and destroying a real worktree (and
    // its branch) over one is far worse than an unfiled row. The error is held
    // so the env pin and hooks above have already run.
    let filing_error = folder.and_then(|folder_name| {
        retry_creation_folder_filing(|| {
            file_registered_worktree(db, &root_s, &path_s, &folder_name)
        })
        .err()
        .and_then(|e| {
            let err = anyhow::anyhow!(
                "{e}; the worktree at {path_s} was created, registered and set up, \
                     but NOT filed into {folder_name:?}; retry the filing with \
                     `thegn wt folder {path_s:?} {folder_name:?}` once the cause above is fixed"
            );
            // A configured default never fails the command: surface it as
            // a warning and let the caller print the path and exit 0.
            if folder_source == FolderSource::Configured {
                msg::warn(&err.to_string());
                None
            } else {
                Some(err)
            }
        })
    });
    Ok((path_s, filing_error))
}

/// Whether a linked checkout (not just a leftover directory) is at `path`.
fn has_checkout(path: &std::path::Path) -> bool {
    path.join(".git").exists()
}

/// Retry only the final filing operation. Checkout creation, registration and
/// setup have already completed, so a transient SQLite lock must never rerun
/// them or make the caller guess which worktree was created.
fn retry_creation_folder_filing<T>(f: impl FnMut() -> Result<T>) -> Result<T> {
    thegn_core::db::retry_transient(f)
}

/// Soft-file a freshly registered worktree into the configured `default_folder`
/// for the control-API / session-fork creation path (no explicit folder field
/// there). A configured default never fails creation: any problem is returned
/// as a warning string for the caller to log, and the worktree stays unfiled.
/// Returns `None` when nothing was configured or filing succeeded.
pub(crate) fn file_configured_default(
    db: &Db,
    configured: Option<&str>,
    repo_path: &str,
    worktree_path: &str,
) -> Option<String> {
    file_configured_default_with(configured, worktree_path, |name| {
        file_registered_worktree(db, repo_path, worktree_path, name)
    })
}

fn file_configured_default_with(
    configured: Option<&str>,
    worktree_path: &str,
    mut file: impl FnMut(&str) -> Result<()>,
) -> Option<String> {
    let (name, _) = effective_folder(None, configured)?;
    let filed = retry_creation_folder_filing(|| file(name));
    filed.err().map(|e| {
        format!("default_folder {name:?} not applied to {worktree_path}: {e}; left unfiled")
    })
}

/// Select the command-line folder when supplied, otherwise the configured
/// default. Kept at the shared creation boundary so single and batched paths
/// apply the same policy.
fn effective_folder<'a>(
    explicit: Option<&'a str>,
    configured: Option<&'a str>,
) -> Option<(&'a str, FolderSource)> {
    explicit
        .map(|name| (name, FolderSource::Explicit))
        .or(configured.map(|name| (name, FolderSource::Configured)))
}

/// Where the folder for a new worktree came from. An explicit `--folder` is
/// strict (any filing problem is an error); the configured default is
/// best-effort and can only ever produce warnings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FolderSource {
    Explicit,
    Configured,
}

/// Longest accepted folder name, in characters (after trimming).
pub(crate) const MAX_FOLDER_NAME_CHARS: usize = 64;

/// Typed failures of the shared folder-assignment path, attached to the
/// `anyhow::Error` so the control mapper downcasts instead of matching message
/// text. The `Display` strings are the CLI's user-facing messages.
#[derive(Debug)]
pub(crate) enum FolderAssignError {
    /// The path is not a git worktree.
    NotWorktree(String),
    /// The worktree has no registered row (clear only).
    NotFound(String),
    /// The folder name is blank, over-long or contains control characters.
    InvalidName(String),
    /// The worktree is already registered under a different repo — a
    /// persistent condition, not a race.
    RepoMismatch(String),
    /// The worktree/folder identity changed between lookup and write.
    Conflict(String),
}

impl std::fmt::Display for FolderAssignError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotWorktree(m)
            | Self::NotFound(m)
            | Self::InvalidName(m)
            | Self::RepoMismatch(m)
            | Self::Conflict(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for FolderAssignError {}

/// Validate before touching the folder table: `ensure_folder` intentionally
/// accepts empty strings for its lower-level callers. Blank is always refused;
/// hygiene limits apply only to NEW names ([`validate_new_folder_name`]), so a
/// folder created elsewhere (the TUI has no cap) stays assignable.
pub(crate) fn validate_folder_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(anyhow::Error::new(FolderAssignError::InvalidName(
            "folder name must not be empty".into(),
        )));
    }
    Ok(name.to_string())
}

/// Hygiene for a name that would CREATE a folder: no control characters, at
/// most [`MAX_FOLDER_NAME_CHARS`] characters.
pub(crate) fn validate_new_folder_name(name: &str) -> Result<String> {
    let name = validate_folder_name(name)?;
    let invalid = |m: String| anyhow::Error::new(FolderAssignError::InvalidName(m));
    if name.chars().any(char::is_control) {
        return Err(invalid(
            "folder name must not contain control characters".into(),
        ));
    }
    if name.chars().count() > MAX_FOLDER_NAME_CHARS {
        return Err(invalid(format!(
            "folder name must be at most {MAX_FOLDER_NAME_CHARS} characters"
        )));
    }
    Ok(name.to_string())
}

/// Everything about filing that is knowable before a worktree exists: the name
/// is valid, and the workspace has not been explicitly removed (a tombstoned
/// workspace is honoured rather than resurrected by filing, and the refusal
/// persists, so creating a worktree first would strand it unfiled). Returns the
/// trimmed folder name.
fn check_folder_fileable(db: &Db, repo_path: &str, folder_name: &str) -> Result<String> {
    let folder_name = validate_folder_name(folder_name)?;
    // Same matching `ensure_folder` uses: an existing folder is accepted as-is.
    let exists = db
        .folders_for_workspace(repo_path)?
        .iter()
        .any(|f| f.name.trim().eq_ignore_ascii_case(&folder_name));
    if !exists {
        validate_new_folder_name(&folder_name)?;
    }
    if db.workspace_tombstoned(repo_path)? {
        return Err(thegn_core::store::WorkspaceTombstonedError {
            repo_path: repo_path.to_string(),
        }
        .into());
    }
    Ok(folder_name)
}

/// Find or create the repo-scoped folder, then use the identity-checked write.
/// Reading the row back is required because the DB match is trimmed and
/// case-insensitive while the identity guard deliberately compares exactly.
fn file_registered_worktree(
    db: &Db,
    repo_path: &str,
    worktree_path: &str,
    folder_name: &str,
) -> Result<()> {
    let folder_name = check_folder_fileable(db, repo_path, folder_name)?;
    // A row registered under a different repo can never be filed here: refuse
    // before any write (workspace row, folder) so a rejected call leaves nothing.
    if let Some(row) = db.worktree_record(worktree_path)?
        && row.repo_root != repo_path
    {
        return Err(anyhow::Error::new(FolderAssignError::RepoMismatch(
            format!(
                "worktree {worktree_path} is registered under a different repository ({})",
                row.repo_root
            ),
        )));
    }
    // `folders.repo_path` REFERENCES `workspaces(repo_path)`, and that row is
    // otherwise only ever written by the compositor's hydration — so filing from
    // the CLI against a repo that has never been opened in the TUI would fail
    // with a raw `FOREIGN KEY constraint failed`. Register it first, mirroring
    // hydrate's name/kind rule. A workspace the user explicitly removed is
    // tombstoned: honour that instead of resurrecting it as a side effect of
    // filing a folder.
    let (workspace_name, workspace_kind) =
        crate::workspace_identity::workspace_identity(repo_path, Some("repo"));
    let folder_id = db.ensure_folder(repo_path, &folder_name, &workspace_name, workspace_kind)?;
    let folder = db
        .folders_for_workspace(repo_path)?
        .into_iter()
        .find(|folder| folder.folder_id == folder_id && folder.repo_path == repo_path)
        .ok_or_else(|| {
            anyhow::Error::new(FolderAssignError::Conflict(
                "folder disappeared before worktree filing".into(),
            ))
        })?;
    if !db.set_worktree_folder_if_identity(worktree_path, repo_path, folder_id, &folder.name)? {
        return Err(anyhow::Error::new(FolderAssignError::Conflict(
            "worktree or folder identity changed before filing".into(),
        )));
    }
    Ok(())
}

/// Register only when the row is genuinely absent, so filing also works for a
/// worktree not yet in the sidebar cache. An existing row keeps its identity:
/// `put_worktree` rewrites `tab_name`/`branch` from the live branch, which would
/// rename a drifted worktree's tab (and can trip the THE-516 ambiguity check
/// against a stale sibling). The caller supplies identity discovered from Git.
fn register_and_file_worktree(
    db: &Db,
    repo_path: &str,
    worktree_path: &str,
    branch: &str,
    folder_name: &str,
) -> Result<()> {
    if db.worktree_record(worktree_path)?.is_none() {
        let slug = thegn_core::repo::repo_slug_with_checked(db, std::path::Path::new(repo_path))?;
        let tab = thegn_core::repo::branch_tab(&slug, branch);
        db.put_worktree(&tab, repo_path, worktree_path, branch, None, None)?;
    }
    file_registered_worktree(db, repo_path, worktree_path, folder_name)
}

/// `--clear`: unfile an existing row without ever creating one. Returns whether
/// a row existed.
pub(crate) fn clear_folder_if_registered(db: &Db, worktree_path: &str) -> Result<bool> {
    if db.worktree_record(worktree_path)?.is_none() {
        return Ok(false);
    }
    db.set_worktree_folder(worktree_path, None)?;
    Ok(true)
}

fn claim(cfg: &thegn_core::config::Config, paths: &[String]) -> Result<()> {
    let owner = thegn_core::worktree_owner::InstanceOwner::current();
    if !paths.is_empty() {
        for path in paths {
            let path = std::fs::canonicalize(path).with_context(|| format!("worktree {path}"))?;
            let root = thegn_core::repo::main_worktree(&path)
                .ok_or_else(|| anyhow::anyhow!("not a git worktree: {}", path.display()))?;
            thegn_core::worktree_owner::claim(&root, &path, &owner, true)
                .map_err(|reason| crate::public_refusal(msg::terminal_safe(&reason)))?;
            outln!("claimed {}", path.display());
        }
        return Ok(());
    }
    let report = claim_registered(cfg, &Db::open()?, &owner)?;
    for (path, reason) in &report.kept {
        msg::warn(&format!("kept {path}: {reason}"));
    }
    outln!(
        "Claimed {} worktrees for {owner}; {} already owned, {} kept",
        report.stamped,
        report.already_ours,
        report.kept.len()
    );
    Ok(())
}

#[derive(Debug, Default)]
struct ClaimReport {
    stamped: usize,
    already_ours: usize,
    /// Path and reason of each row left alone.
    kept: Vec<(String, String)>,
}

/// Stamp every local worktree row of `db` that has no owner yet. One row that
/// cannot be stamped never stops the rest.
fn claim_registered(
    cfg: &thegn_core::config::Config,
    db: &Db,
    owner: &thegn_core::worktree_owner::InstanceOwner,
) -> Result<ClaimReport> {
    use thegn_core::worktree_owner::Claim;
    let mut report = ClaimReport::default();
    let mut ambient_cache = std::collections::HashMap::new();
    for row in db.worktrees()? {
        let remote = crate::hydrate::row_is_remote_effective(
            db,
            cfg,
            &row.location,
            row.env_name.as_deref(),
            &row.repo_root,
            &mut ambient_cache,
        );
        if remote || row.repo_root.is_empty() || row.worktree == row.repo_root {
            continue;
        }
        match thegn_core::worktree_owner::claim(
            std::path::Path::new(&row.repo_root),
            std::path::Path::new(&row.worktree),
            owner,
            false,
        ) {
            Ok(Claim::Stamped) => report.stamped += 1,
            Ok(Claim::AlreadyOurs) => report.already_ours += 1,
            Ok(Claim::Refused(reason)) | Err(reason) => report.kept.push((row.worktree, reason)),
        }
    }
    Ok(report)
}

/// Say who owns a worktree of another thegn instance, before anything else
/// about it is reported or asked.
fn refuse_foreign(root: &std::path::Path, path: &std::path::Path) -> Result<()> {
    let Some(reason) = thegn_core::worktree_owner::refusal(root, path) else {
        return Ok(());
    };
    let path = path.display().to_string();
    let path = msg::terminal_safe(&path);
    Err(crate::public_refusal(format!(
        "{path} is {reason}. Use that instance, or run `thegn wt claim {path}` to take it over."
    )))
}

fn reopen(path: &str) -> Result<()> {
    let path = std::fs::canonicalize(path)?;
    let root = thegn_core::repo::main_worktree(&path)
        .ok_or_else(|| anyhow::anyhow!("not a git worktree: {}", path.display()))?;
    anyhow::ensure!(root != path, "the main checkout is never closed");
    refuse_foreign(&root, &path)?;
    let db = Db::open()?;
    anyhow::ensure!(
        db.is_known_repo(&root.to_string_lossy())?,
        "repo is not registered; open {} first",
        root.display()
    );
    let identity = worktree::inspect_registered(&root, &path)?;
    let branch = identity
        .branch()
        .ok_or_else(|| anyhow::anyhow!("cannot reopen a detached worktree"))?;
    let branch = std::str::from_utf8(branch.raw())?;
    let keys = thegn_core::worktree_suppress::keys_for(&path)?;
    let root = root.to_string_lossy().into_owned();
    let path = path.to_string_lossy().into_owned();
    let slug = thegn_core::repo::repo_slug_with_checked(&db, std::path::Path::new(&root))?;
    let tab = thegn_core::repo::branch_tab(&slug, branch);
    let was_suppressed =
        thegn_core::worktree_suppress::reopen(&db, &keys, &tab, &root, &path, branch)?;
    outln!("{path}");
    if !was_suppressed {
        msg::info("worktree had no close record; it was registered anyway");
    }
    Ok(())
}

/// A path resolved (through git) to its actual worktree: everything the filing
/// write needs, gathered without touching the DB.
pub(crate) struct FolderTarget {
    pub repo_path: String,
    pub worktree_path: String,
    pub branch: String,
}

fn not_worktree(target: &std::path::Path) -> anyhow::Error {
    anyhow::Error::new(FolderAssignError::NotWorktree(format!(
        "not a git worktree: {}",
        target.display()
    )))
}

/// Folder persistence uses SQLite string keys, so reject native paths that
/// cannot round-trip through that key format before any database access.
fn folder_key(path: &std::path::Path) -> Result<String> {
    path.to_str().map(str::to_owned).ok_or_else(|| {
        anyhow::anyhow!(
            "worktree path cannot be represented by the folder database key: {}",
            path.display()
        )
    })
}

/// Resolve a path to its worktree root (git subprocesses; never call while
/// holding the daemon DB lock).
pub(crate) fn resolve_worktree_root(target: &std::path::Path) -> Result<std::path::PathBuf> {
    thegn_core::repo::worktree_root_for_cwd(target).ok_or_else(|| not_worktree(target))
}

/// Resolve a path to worktree root, repo and live branch identity (git
/// subprocesses; never call while holding the daemon DB lock).
pub(crate) fn resolve_folder_target(target: &std::path::Path) -> Result<FolderTarget> {
    let worktree_root = resolve_worktree_root(target)?;
    let repo_root =
        thegn_core::repo::main_worktree(&worktree_root).ok_or_else(|| not_worktree(target))?;
    let branch = resolve_folder_branch(&worktree_root)
        .with_context(|| format!("resolving worktree identity in {}", worktree_root.display()))?;
    Ok(FolderTarget {
        repo_path: folder_key(&repo_root)?,
        worktree_path: folder_key(&worktree_root)?,
        branch,
    })
}

fn resolve_folder_branch(worktree_root: &std::path::Path) -> Result<String> {
    let loc = GitLoc::Local(worktree_root.to_path_buf());
    match loc.git_text(&["symbolic-ref", "--short", "-q", "HEAD"]) {
        Ok(branch) if !branch.is_empty() => Ok(branch),
        Ok(_) => anyhow::bail!("Git returned an empty worktree branch"),
        Err(error) if base_is_absent(&error) => {
            let commit = loc
                .git_text(&["rev-parse", "--short", "HEAD"])
                .map_err(|error| anyhow::anyhow!("Git detached HEAD probe failed: {error}"))
                .context("reading detached HEAD")?;
            if commit.is_empty() {
                anyhow::bail!("Git returned an empty detached HEAD");
            }
            Ok(format!("detached-{commit}"))
        }
        Err(error) => Err(anyhow::anyhow!(
            "could not read the worktree branch: {error}"
        )),
    }
}

/// File a resolved target into `folder_name`. Everything knowable up front is
/// validated BEFORE the first write, so a rejected call never registers the
/// worktree row as a side effect. Returns the worktree path.
pub(crate) fn file_folder_target(
    db: &Db,
    target: &FolderTarget,
    folder_name: &str,
) -> Result<String> {
    let folder_name = check_folder_fileable(db, &target.repo_path, folder_name)?;
    register_and_file_worktree(
        db,
        &target.repo_path,
        &target.worktree_path,
        &target.branch,
        &folder_name,
    )?;
    Ok(target.worktree_path.clone())
}

/// Refuse, before ANY worktree exists, a folder name the batch would have to
/// CREATE in some target repo but that fails the new-name rules. A repo that
/// already has a matching folder accepts the name as-is (read-only lookup).
fn preflight_new_folder_name<'a>(
    db: &Db,
    repo_roots: impl IntoIterator<Item = &'a str>,
    folder_name: &str,
) -> Result<()> {
    for repo in repo_roots {
        let exists = db
            .folders_for_workspace(repo)?
            .iter()
            .any(|f| f.name.trim().eq_ignore_ascii_case(folder_name.trim()));
        if !exists {
            validate_new_folder_name(folder_name)?;
        }
    }
    Ok(())
}

/// Resolve the supplied directory through Git and file/unfile that actual
/// worktree. A plain directory or a non-Git path is an explicit refusal.
fn folder(target: &str, name: Option<&str>, clear: bool) -> Result<()> {
    if !clear && name.is_none() {
        anyhow::bail!("provide a folder name or use --clear");
    }
    let folder_name = name.map(validate_folder_name).transpose()?;
    let target = super::resolve_worktree(Some(target.to_string()));
    // Resolve through git BEFORE opening the DB: a non-git path must fail
    // without opening (or creating) it.
    if let Some(folder_name) = folder_name {
        let resolved = resolve_folder_target(&target)?;
        let db = Db::open()?;
        let worktree_path = file_folder_target(&db, &resolved, &folder_name)?;
        outln!("Filed {worktree_path} into folder \"{folder_name}\"");
    } else {
        let worktree_path = folder_key(&resolve_worktree_root(&target)?)?;
        let db = Db::open()?;
        // Never register on --clear: an unregistered worktree has no folder.
        if clear_folder_if_registered(&db, &worktree_path)? {
            outln!("Unfiled {worktree_path}");
        } else {
            outln!("Nothing to clear: {worktree_path} is not registered, so it is in no folder");
        }
    }
    Ok(())
}

/// The result of probing every program member for the feature branch: readable
/// members with their answer, and members Git could not answer for (repo name,
/// reason). An unreadable member is a failure of that member, never "branch absent".
struct MemberProbes {
    states: Vec<thegn_core::project::MemberBranchState>,
    unreadable: Vec<(String, String)>,
}

fn member_branch_states(
    members: &[(String, String)],
    branch: &str,
    repos_filter: Option<&[String]>,
) -> MemberProbes {
    let mut probes = MemberProbes {
        states: Vec::new(),
        unreadable: Vec::new(),
    };
    for (root, repo_name) in members {
        // Only the members the requested filter selects are acted on, so
        // probing the rest would just pay for extra Git subprocesses.
        if let Some(filter) = repos_filter
            && !filter.iter().any(|name| name == repo_name)
        {
            continue;
        }
        match worktree::branch_exists_checked(std::path::Path::new(root), branch) {
            Ok(has_branch) => probes.states.push(thegn_core::project::MemberBranchState {
                repo_root: root.clone(),
                repo_name: repo_name.clone(),
                has_branch,
            }),
            Err(reason) => probes.unreadable.push((repo_name.clone(), reason)),
        }
    }
    probes
}

fn plan_member_probes(
    branch: &str,
    probes: &MemberProbes,
    repos_filter: Option<&[String]>,
) -> (
    thegn_core::project::BatchedCreatePlan,
    Vec<(String, String)>,
) {
    let unreadable: Vec<(String, String)> = probes
        .unreadable
        .iter()
        .filter(|(repo, _)| {
            repos_filter.is_none_or(|filter| filter.iter().any(|name| name == repo))
        })
        .cloned()
        .collect();
    let mut plan = thegn_core::project::plan_batched_create(branch, &probes.states, repos_filter);
    plan.unknown_repos.retain(|name| {
        !probes
            .unreadable
            .iter()
            .any(|(unreadable_repo, _)| unreadable_repo == name)
    });
    (plan, unreadable)
}

/// Parse `--repos a,b`. An explicit filter that names no member (`--repos ""`,
/// `--repos ,`) is a usage error: it would otherwise select nothing and exit 0.
fn parse_repos_filter(repos: Option<&str>) -> Result<Option<Vec<String>>> {
    let Some(raw) = repos else {
        return Ok(None);
    };
    let names: Vec<String> = raw
        .split(',')
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
        .collect();
    if names.is_empty() {
        return Err(crate::public_refusal(
            "--repos needs at least one member name",
        ));
    }
    Ok(Some(names))
}

/// `wt new --program <p>` — batched cross-repo feature creation. Resolves ONE
/// linked branch name (prefix + slug, applied once — per-repo prefix overrides
/// are NOT re-applied, so identity is literal) and creates that exact branch +
/// worktree in each member repo (or a `--repos` subset), running the same
/// per-repo pipeline independently. Per-member outcomes are reported; a failure
/// never rolls back siblings, and a re-run attaches (reports `exists`) members
/// that already have the branch — so retry-after-partial-failure completes the
/// set. Exits non-zero if any member failed.
// One call site, and every argument is a distinct CLI flag forwarded verbatim —
// a struct would only rename the same fields. Same judgement as `config_write`.
#[allow(clippy::too_many_arguments)]
fn new_batched(
    cfg: &Config,
    name: Option<String>,
    program_name: &str,
    repos: Option<String>,
    base: Option<String>,
    env: Option<String>,
    profile: Option<String>,
    folder: Option<String>,
    json: bool,
) -> Result<()> {
    use thegn_core::project::{self, MemberPlan};
    use thegn_core::store::ProjectStore;
    let repos_filter = parse_repos_filter(repos.as_deref())?;
    let profile = profile
        .as_deref()
        .map(thegn_core::sandbox_pin::parse_pin)
        .transpose()?;

    let Some(feature) = name.filter(|n| !n.trim().is_empty()) else {
        anyhow::bail!(
            "a --program feature needs a name: `thegn wt new <name> --program {program_name}`"
        );
    };
    thegn_core::identity::validate_path_identity_name(&feature, "worktree name", true)
        .map_err(anyhow::Error::new)?;
    if let Some(env_name) = env.as_deref() {
        thegn_core::identity::validate_path_identity_name(env_name, "execution env name", false)
            .map_err(anyhow::Error::new)?;
    }
    if let Some(base) = base.as_deref() {
        thegn_core::git_operand::revision(base).map_err(anyhow::Error::new)?;
    }
    let folder = folder.as_deref().map(validate_folder_name).transpose()?;

    // A --env must name a defined environment (or the implicit "default").
    if let Some(e) = env.as_deref()
        && e != "default"
        && !cfg.env.contains_key(e)
    {
        let mut known: Vec<&str> = cfg.env.keys().map(String::as_str).collect();
        known.sort_unstable();
        return Err(anyhow::Error::new(super::NotFound(format!(
            "no [env.{e}] defined (known: default{}{})",
            if known.is_empty() { "" } else { ", " },
            known.join(", ")
        ))));
    }
    refuse_dev_env_on_stable_daemon(cfg, env.as_deref())?;

    let db = Db::open()?;
    let proj = db
        .list_projects()?
        .into_iter()
        .find(|p| p.name == program_name)
        .ok_or_else(|| {
            super::NotFound(format!(
                "no program named {program_name:?} (create it with `thegn program create {program_name}`)"
            ))
        })?;
    let members = db.project_members(proj.project_id)?;
    if members.is_empty() {
        anyhow::bail!(
            "program {program_name} has no member repos — assign some with \
             `thegn program assign {program_name} <repo>`"
        );
    }

    // Resolve the single, literal branch name ONCE (no per-repo dedup), then
    // probe each member for it (exact existence) to classify create vs attach.
    let branch = project::feature_branch_name(&feature, &cfg.branch_prefix)
        .map_err(|e| anyhow::anyhow!(e))?;
    let probes = member_branch_states(&members, &branch, repos_filter.as_deref());

    let (plan, unreadable) = plan_member_probes(&branch, &probes, repos_filter.as_deref());

    if let Some(name) = folder.as_deref() {
        preflight_new_folder_name(
            &db,
            plan.members
                .iter()
                .filter(|m| matches!(m.plan, MemberPlan::Create))
                .map(|m| m.repo_root.as_str()),
            name,
        )?;
    }

    // Execute member by member — each independent, no rollback of siblings.
    #[derive(serde::Serialize)]
    struct MemberOutcome {
        repo: String,
        status: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    }
    let mut outcomes: Vec<MemberOutcome> =
        Vec::with_capacity(plan.members.len() + unreadable.len());
    for (repo, error) in unreadable {
        outcomes.push(MemberOutcome {
            repo,
            status: "failed",
            path: None,
            error: Some(error),
        });
    }
    for m in &plan.members {
        match m.plan {
            MemberPlan::Exists => outcomes.push(MemberOutcome {
                repo: m.repo_name.clone(),
                status: "exists",
                path: None,
                error: None,
            }),
            MemberPlan::Create => {
                let root = std::path::PathBuf::from(&m.repo_root);
                let resolved_base = match base.as_ref().filter(|b| !b.trim().is_empty()).cloned() {
                    Some(base) => base,
                    None => match worktree::resolve_base_checked(&root, cfg) {
                        Ok(base) => base,
                        Err(error) => {
                            outcomes.push(MemberOutcome {
                                repo: m.repo_name.clone(),
                                status: "failed",
                                path: None,
                                error: Some(error),
                            });
                            continue;
                        }
                    },
                };
                match base_has_commits(&root, &resolved_base) {
                    Ok(true) => {}
                    Ok(false) => {
                        outcomes.push(MemberOutcome {
                            repo: m.repo_name.clone(),
                            status: "failed",
                            path: None,
                            error: Some(format!("base '{resolved_base}' has no commits")),
                        });
                        continue;
                    }
                    Err(error) => {
                        outcomes.push(MemberOutcome {
                            repo: m.repo_name.clone(),
                            status: "failed",
                            path: None,
                            error: Some(error.to_string()),
                        });
                        continue;
                    }
                }
                match create_and_register(
                    cfg,
                    &root,
                    &branch,
                    &resolved_base,
                    WorktreeCreateOptions {
                        env: env.as_deref(),
                        profile,
                        folder: folder.as_deref(),
                    },
                    &db,
                ) {
                    Ok((path, None)) => outcomes.push(MemberOutcome {
                        repo: m.repo_name.clone(),
                        status: "created",
                        path: Some(path),
                        error: None,
                    }),
                    // Only the filing step failed: the worktree is real, so
                    // report where it is rather than hiding it.
                    Ok((path, Some(e))) => outcomes.push(MemberOutcome {
                        repo: m.repo_name.clone(),
                        status: "failed",
                        path: Some(path),
                        error: Some(e.to_string()),
                    }),
                    Err(e) => outcomes.push(MemberOutcome {
                        repo: m.repo_name.clone(),
                        status: "failed",
                        path: None,
                        error: Some(e.to_string()),
                    }),
                }
            }
        }
    }

    let any_failed = outcomes.iter().any(|o| o.status == "failed");

    if json {
        // The field is a borrowed slice, so serde hands the predicate a
        // `&&[String]` — `Vec::is_empty` does not apply to it.
        fn no_unknown_repos(v: &&[String]) -> bool {
            v.is_empty()
        }
        #[derive(serde::Serialize)]
        struct Report<'a> {
            project: &'a str,
            branch: &'a str,
            members: &'a [MemberOutcome],
            #[serde(skip_serializing_if = "no_unknown_repos")]
            unknown_repos: &'a [String],
        }
        super::emit_json(&Report {
            project: program_name,
            branch: &branch,
            members: &outcomes,
            unknown_repos: &plan.unknown_repos,
        })?;
    } else {
        outln!("program {program_name}: feature branch {branch}");
        for o in &outcomes {
            match (o.status, &o.path, &o.error) {
                ("created", Some(p), _) => outln!("  {} created  {}", o.repo, p),
                ("exists", ..) => outln!("  {} exists   (attached)", o.repo),
                ("failed", Some(p), Some(e)) => outln!("  {} FAILED   {} ({})", o.repo, e, p),
                ("failed", _, Some(e)) => outln!("  {} FAILED   {}", o.repo, e),
                _ => outln!("  {} {}", o.repo, o.status),
            }
        }
        for u in &plan.unknown_repos {
            outln!("  (warning) --repos {u:?} matches no member of {program_name}");
        }
    }

    if any_failed {
        // Non-zero exit so scripts detect a partial set and re-run to attach the
        // succeeded members. The per-member report above already named each.
        anyhow::bail!("one or more members failed — re-run to attach the succeeded members");
    }
    Ok(())
}

/// A single issue fetch needs one task driver, not a worker pool sized to the
/// machine's CPUs.
fn resolve_issue_branch_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

/// Resolve the branch a `--from-issue` worktree should take: fetch the issue
/// from the configured tracker, derive the seed branch ([`thegn_core::issue::issue_branch_seed`]),
/// then de-duplicate against the repo's existing branches — exactly the `D` key
/// / `worktrees.create` derivation, so the doors cannot drift.
fn resolve_issue_branch(
    cfg: &Config,
    root: &std::path::Path,
    issue_id: &str,
    account: Option<&str>,
    config_dir: &std::path::Path,
) -> Result<(String, thegn_core::issue::IssueRef)> {
    resolve_issue_branch_lazy(cfg, root, issue_id, account, || {
        crate::cmd::issue::skipped_plugin_issue_providers(cfg, config_dir)
    })
}

#[cfg(test)]
fn resolve_issue_branch_with(
    cfg: &Config,
    root: &std::path::Path,
    issue_id: &str,
    account: Option<&str>,
    skipped: &[String],
) -> Result<String> {
    resolve_issue_branch_lazy(cfg, root, issue_id, account, || skipped.to_vec())
        .map(|(branch, _)| branch)
}

fn resolve_issue_branch_lazy(
    cfg: &Config,
    root: &std::path::Path,
    issue_id: &str,
    account: Option<&str>,
    skipped: impl Fn() -> Vec<String>,
) -> Result<(String, thegn_core::issue::IssueRef)> {
    // Repo-resolved so the repo overlay's restrictions/pins (account filter,
    // team id) apply; the overlay can only narrow, never add accounts.
    let router = thegn_svc::issue::IssueRouter::from_config(&cfg.repo_issues(Some(root)));
    if !router.is_configured() {
        anyhow::bail!("{}", crate::cmd::issue::no_tracker_message(&skipped()));
    }
    let rt = resolve_issue_branch_runtime()?;
    let detail = rt
        .block_on(async {
            if let Some(account) = account {
                return router.get_issue_for_account(issue_id, account).await;
            }
            if let Some((provider, key)) = issue_id.split_once(':')
                && provider.eq_ignore_ascii_case("linear")
                && is_linear_issue_key(key)
                && let Some((team, _)) = key.split_once('-')
            {
                return router.get_issue_for_unique_team(issue_id, team).await;
            }
            router.get_issue(issue_id).await
        })
        .map_err(|e| {
            anyhow::anyhow!(
                "{}",
                fetch_issue_error_message(issue_id, &e.to_string(), &skipped())
            )
        })?;
    let seed = thegn_core::issue::issue_branch_seed(
        detail.issue.branch_hint.as_deref(),
        &detail.issue.number,
    )?;
    let taken = worktree::BranchSet::load_checked(root).map_err(anyhow::Error::msg)?;
    let issue_ref = thegn_core::issue::IssueRef::of(&detail.issue)
        .ok_or_else(|| anyhow::anyhow!("tracker did not identify the selected issue account"))?;
    Ok((worktree::dedupe(&seed, &taken), issue_ref))
}

fn is_linear_issue_key(key: &str) -> bool {
    let Some((team, number)) = key.split_once('-') else {
        return false;
    };
    !team.is_empty()
        && team.bytes().all(|byte| byte.is_ascii_alphanumeric())
        && !number.is_empty()
        && number.bytes().all(|byte| byte.is_ascii_digit())
}

fn fetch_issue_error_message(issue_id: &str, error: &str, skipped: &[String]) -> String {
    let account_hint =
        if error.contains("ambiguous across accounts") || error.contains("AmbiguousAccount") {
            "; rerun with --account <name>"
        } else {
            ""
        };
    format!(
        "fetch issue {issue_id}: {error}{account_hint}{}",
        crate::cmd::issue::plugin_fetch_hint(skipped)
    )
}

fn unreadable_note(unreadable_roots: &[String]) -> String {
    if unreadable_roots.is_empty() {
        String::new()
    } else {
        format!(
            " (could not read repositories: {})",
            unreadable_roots.join(", ")
        )
    }
}

/// The NotFound text. It lists the LIVE branches Git reported — registry
/// branches are creation metadata and can no longer match — and names any repo
/// root that could not be read, since the target may live there.
fn no_match_message(target: &str, live_branches: &[String], unreadable_roots: &[String]) -> String {
    let mut known: Vec<&str> = live_branches.iter().map(String::as_str).collect();
    known.sort_unstable();
    known.dedup();
    format!(
        "no worktree matches '{target}' (live branches: {}){}",
        if known.is_empty() {
            "none".into()
        } else {
            known.join(", ")
        },
        unreadable_note(unreadable_roots)
    )
}

/// `--delete-branch` runs `git branch -D` (force, no merged check) on the LIVE
/// branch, so it is refused unless that is provably the branch this worktree
/// was created for, and never for the repository's default branch or the one
/// the main worktree has checked out.
fn check_branch_deletable(
    live: &str,
    recorded: Option<&str>,
    default_branch: Option<&str>,
    main_checked_out: Option<&str>,
) -> Result<()> {
    if live.is_empty() {
        return Ok(());
    }
    if let Some(recorded) = recorded.filter(|r| !r.is_empty() && *r != live) {
        anyhow::bail!(
            "refusing --delete-branch: the worktree was created on branch '{recorded}' but \
             currently has '{live}' checked out. Check out '{recorded}' and rerun, or delete \
             the branch by hand"
        );
    }
    if default_branch == Some(live) || main_checked_out == Some(live) {
        anyhow::bail!(
            "refusing --delete-branch: '{live}' is the repository's default / main-worktree \
             branch; delete it by hand if you really mean to"
        );
    }
    Ok(())
}

/// The two Git answers `--delete-branch` is checked against: the default branch and the branch the main
/// worktree has checked out (`None` = detached). A read that fails is a refusal, never "not protected".
fn delete_branch_guard_inputs(root: &std::path::Path) -> Result<(String, Option<String>)> {
    let default_branch = worktree::default_branch_checked(root)
        .map_err(|reason| anyhow::anyhow!("refusing --delete-branch: {reason}"))?;
    let main_checked_out = crate::merge_ops::branch_of(root).map_err(|reason| {
        anyhow::anyhow!(
            "refusing --delete-branch: could not read the branch checked out in {}: {reason}",
            root.display()
        )
    })?;
    Ok((default_branch, main_checked_out))
}

/// Whether `base` names a commit in `root`. `git rev-parse --verify --quiet` exits 1 (empty stderr) when it
/// does not; any other failure is an error, not "no commits".
pub(crate) fn base_has_commits(root: &std::path::Path, base: &str) -> Result<bool> {
    thegn_core::git_operand::revision(base).map_err(anyhow::Error::new)?;
    let loc = thegn_core::remote::GitLoc::Local(root.to_path_buf());
    match loc.git_text(&["rev-parse", "--verify", "--quiet", "--end-of-options", base]) {
        Ok(_) => Ok(true),
        Err(error) if base_is_absent(&error) => Ok(false),
        Err(error) => Err(anyhow::anyhow!(
            "could not verify base '{base}' in {}: {error}",
            root.display()
        )),
    }
}

fn base_is_absent(error: &thegn_core::git_run::GitTextError) -> bool {
    matches!(
        error,
        thegn_core::git_run::GitTextError::Failed(
            thegn_core::git_run::GitOutcome::Exit {
                code: Some(1),
                stderr_tail,
            }
        ) if stderr_tail.is_empty()
    )
}

/// The live branch of an unregistered linked worktree addressed by path. Without `--delete-branch` the
/// branch is only a label (an unreadable or detached HEAD stays an empty label, as before); with it, the
/// branch decides what gets force-deleted, so an unreadable or detached HEAD refuses.
fn unregistered_live_branch(worktree: &std::path::Path, delete_branch: bool) -> Result<String> {
    match crate::merge_ops::branch_of(worktree) {
        Ok(Some(branch)) => Ok(branch),
        Ok(None) if delete_branch => anyhow::bail!(
            "cannot delete branch for {}: Git did not provide a live branch (detached HEAD)",
            worktree.display()
        ),
        Err(reason) if delete_branch => anyhow::bail!(
            "cannot delete branch for {}: could not read the live branch: {reason}",
            worktree.display()
        ),
        Ok(None) | Err(_) => Ok(String::new()),
    }
}

/// Which branch `--delete-branch` acts on when Git gave no live branch.
#[derive(Debug, PartialEq, Eq)]
enum BranchChoice {
    Live(String),
    Recorded,
    Skip,
}

/// A live branch wins; for a remote/in-env row with no live branch the recorded one is used only
/// when it exists as a local ref; otherwise skip the branch step (teardown still proceeds).
fn branch_for_delete(
    live: Option<&str>,
    recorded: &str,
    remote: bool,
    local_ref_exists: bool,
) -> BranchChoice {
    match live {
        Some(b) => BranchChoice::Live(b.to_string()),
        None if remote && !recorded.is_empty() && local_ref_exists => BranchChoice::Recorded,
        None => BranchChoice::Skip,
    }
}

/// `wt rm` — the TUI's `delete_groups` pipeline, synchronous: resolve →
/// confirm → provider/sandbox teardown → `git worktree remove` → DB cleanup.
pub(super) fn rm(
    cfg: &Config,
    target: &str,
    delete_branch: bool,
    yes: bool,
    discard_sandbox: bool,
    discard_changes: bool,
    legacy_force: bool,
) -> Result<()> {
    rm_with(
        cfg,
        target,
        delete_branch,
        yes,
        discard_sandbox,
        discard_changes,
        legacy_force,
        true,
    )
}

fn should_observe_remote_rows(force: bool, local_hit: bool) -> bool {
    !force && !local_hit
}

fn observe_remote_rows_if_needed<T>(
    force: bool,
    local_hit: bool,
    rows: &[T],
    mut observe: impl FnMut(&[T]),
) {
    if should_observe_remote_rows(force, local_hit) && !rows.is_empty() {
        observe(rows);
    }
}

/// Whether local rows already resolve `wt rm <target>`, so remote rows need no
/// live read. A local live branch equal to `target` or to its prefixed short
/// form (`fix-one` → `tg/fix-one`) both count: either is a match the user can
/// see, and reading every remote row instead would stall on a dead host.
fn local_rm_hit<'a>(
    path_matched: bool,
    mut local_live_branches: impl Iterator<Item = Option<&'a str>>,
    target: &str,
    prefixed_target: &str,
) -> bool {
    path_matched
        || local_live_branches
            .any(|branch| branch == Some(target) || branch == Some(prefixed_target))
}

fn recorded_remote_branch_matches(
    row: &thegn_core::models::WorktreeRow,
    target: &str,
    prefixed_target: &str,
    live_branch: Option<&str>,
    force: bool,
) -> bool {
    live_branch == Some(target)
        || (force
            && live_branch.is_none()
            && (row.branch == target || row.branch == prefixed_target))
}

fn resolve_rm_matches<'a, 'b>(
    rows: &'a [thegn_core::models::WorktreeRow],
    target: &str,
    prefixed_target: &str,
    mut live_branch: impl FnMut(&thegn_core::models::WorktreeRow) -> Option<&'b str>,
    mut is_remote: impl FnMut(&thegn_core::models::WorktreeRow) -> bool,
    legacy_force: bool,
) -> Vec<&'a thegn_core::models::WorktreeRow> {
    // Probe each row once; the precedence rules below read the same answers
    // in several passes, and each remote check parses the row's location JSON.
    let mut local_exact = Vec::new();
    let mut local_prefixed = Vec::new();
    let mut exact_matches = Vec::new();
    let mut prefixed_matches = Vec::new();
    for row in rows {
        let live = live_branch(row);
        let remote = is_remote(row);
        if !legacy_force && !remote {
            if live == Some(target) {
                local_exact.push(row);
            }
            if live == Some(prefixed_target) {
                local_prefixed.push(row);
            }
        }
        if recorded_remote_branch_matches(
            row,
            target,
            prefixed_target,
            live,
            legacy_force && remote,
        ) {
            exact_matches.push(row);
        }
        if live == Some(prefixed_target) {
            prefixed_matches.push(row);
        }
    }
    if legacy_force {
        return if exact_matches.is_empty() {
            prefixed_matches
        } else {
            exact_matches
        };
    }
    if !local_exact.is_empty() {
        return local_exact;
    }
    if !local_prefixed.is_empty() {
        return local_prefixed;
    }
    if !exact_matches.is_empty() {
        return exact_matches;
    }
    prefixed_matches
}

/// The control API's `worktrees.remove` (delete leg): the same transaction as
/// `wt rm --yes`, never prompting and never printing. The caller has already
/// confirmed; `force` keeps its `wt rm --force` meaning: hooks may not block,
/// a bound sandbox is discarded, and local changes are discarded.
pub(crate) fn rm_for_control(cfg: &Config, target: &str, force: bool) -> Result<()> {
    let (yes, discard_sandbox, legacy_force, discard_changes) =
        rm_action_policy(true, false, false, force);
    rm_with(cfg, target, false, yes, discard_sandbox, discard_changes, legacy_force, false)
}

/// Resolve `wt rm <target>` to a registered row by path. Rows are checked in
/// registry order so an earlier symlink alias keeps precedence over a later raw
/// spelling; a direct spelling match at that row skips its canonicalize call,
/// while preceding rows still pay it (every row on a miss).
fn find_registered_path_match<'a>(
    rows: &'a [thegn_core::models::WorktreeRow],
    target: &str,
    target_path: &str,
) -> Option<&'a thegn_core::models::WorktreeRow> {
    find_registered_path_match_with(rows, target, target_path, |path| {
        std::fs::canonicalize(path)
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
    })
}

fn find_registered_path_match_with<'a>(
    rows: &'a [thegn_core::models::WorktreeRow],
    target: &str,
    target_path: &str,
    mut canonicalize: impl FnMut(&str) -> Option<String>,
) -> Option<&'a thegn_core::models::WorktreeRow> {
    for row in rows {
        if row.worktree == target || row.worktree == target_path {
            return Some(row);
        }
        if canonicalize(&row.worktree).is_some_and(|path| path == target_path) {
            return Some(row);
        }
    }
    None
}

/// `rm` with control over the stdout `removed <path>` line (`wt prune --json`
/// keeps stdout to a single JSON object).
#[allow(clippy::too_many_arguments)]
pub(super) fn rm_with(
    cfg: &Config,
    target: &str,
    mut delete_branch: bool,
    yes: bool,
    discard_sandbox: bool,
    discard_changes: bool,
    legacy_force: bool,
    announce: bool,
) -> Result<()> {
    let db = Db::open()?;
    let rows = db.worktrees()?;

    // Resolve by exact path first, then by Git's current worktree snapshot.
    // `WorktreeRow.branch` is creation metadata; it selects a remote target only
    // under legacy `--force`, when a live branch read is deliberately skipped.
    let target_path = std::fs::canonicalize(target)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| target.to_string());
    // This instance's database need not list another instance's worktree. A
    // folder that is gone (or remote) cannot name its repository: it is checked
    // below against the root its row records.
    let named = std::path::Path::new(&target_path);
    if named.is_absolute() && named.exists() {
        refuse_foreign(named, named)?;
    }
    let path_match = find_registered_path_match(&rows, target, &target_path);
    // Observe live branches. A repo root git cannot read (stale rows whose repo
    // is gone) must not sink the whole command: its rows become `Unavailable`
    // and we only fail if the final match is empty or ambiguous, naming the
    // roots we could not read. Remote rows never appear in a local `git worktree
    // list`, so they are read through their location; this is an explicit CLI
    // verb (not hydration), so one live read per remote row is acceptable.
    let candidates: Vec<&thegn_core::models::WorktreeRow> = match path_match {
        Some(row) => vec![row],
        None => rows.iter().collect(),
    };
    let mut observations: std::collections::HashMap<
        String,
        crate::worktree_snapshot::BranchObservation,
    > = std::collections::HashMap::new();
    let mut unreadable_roots: Vec<String> = Vec::new();
    let mut local_by_root: std::collections::BTreeMap<&str, Vec<thegn_core::models::WorktreeRow>> =
        Default::default();
    let mut remote_rows: Vec<thegn_core::models::WorktreeRow> = Vec::new();
    let mut remote_paths: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for row in candidates.iter().copied() {
        let remote =
            thegn_core::remote::GitLoc::from_db(&row.worktree, Some(&row.location)).is_remote();
        if remote {
            remote_paths.insert(row.worktree.as_str());
            remote_rows.push((*row).clone());
        } else if !row.repo_root.is_empty() {
            local_by_root
                .entry(row.repo_root.as_str())
                .or_default()
                .push((*row).clone());
        }
    }
    let is_remote = |row: &thegn_core::models::WorktreeRow| {
        remote_paths.contains(row.worktree.as_str())
    };
    for (root, root_rows) in local_by_root {
        match thegn_svc::git::GitBackend::worktrees(
            &*crate::git_handle::get(),
            std::path::Path::new(root),
        ) {
            Ok(snapshot) => observations.extend(crate::worktree_snapshot::join_snapshot(
                &root_rows, &snapshot,
            )),
            Err(_) => unreadable_roots.push(root.to_string()),
        }
    }
    // Local rows are resolved first. A local match short-circuits the remote
    // reads: each is an ssh/provider exec bounded only by `git_read_timeout`
    // (60 s), so a dead host would otherwise stall removing a LOCAL worktree.
    // Skipping them means a remote worktree holding the same branch name is not
    // weighed against the local match; that is acceptable because removal needs
    // an unambiguous match and a local one the user can see is still unique
    // among local rows (the ambiguity check below stays exact for those), while
    // the remote row stays addressable by path. A local short-name match
    // (`{branch_prefix}{target}`) counts too, so it beats a remote row whose
    // live branch is literally `target`; among local rows exact still wins.
    let local_hit = local_rm_hit(
        path_match.is_some(),
        candidates
            .iter()
            .filter(|row| !is_remote(row))
            .map(|row| observations.get(&row.worktree).and_then(|o| o.branch())),
        target,
        &worktree::human_base(target, cfg),
    );
    observe_remote_rows_if_needed(legacy_force, local_hit, &remote_rows, |remote_rows| {
        observations.extend(crate::worktree_snapshot::observe_rows(
            &*crate::git_handle::get(),
            remote_rows,
            crate::worktree_snapshot::RemoteRead::Live,
        ));
    });
    let live_branch = |row: &thegn_core::models::WorktreeRow| {
        observations
            .get(&row.worktree)
            .and_then(|observation| observation.branch())
    };
    let matches: Vec<_> = path_match.map(|row| vec![row]).unwrap_or_else(|| {
        // `wt list` and the docs show the short name (`fix-one` for the branch
        // `tg/fix-one`). In ordinary mode a local exact or short match wins
        // without remote reads. Legacy `--force` keeps its offline exception:
        // recorded remote exact matches retain the historical exact-first pass.
        let prefixed_target = worktree::human_base(target, cfg);
        resolve_rm_matches(
            &rows,
            target,
            &prefixed_target,
            live_branch,
            is_remote,
            legacy_force,
        )
    });
    // (path, live branch, repo root, the matched row's own tab, recorded branch)
    let (path, branch, repo_root, row_tab, recorded_branch) = match matches.as_slice() {
        [w] => {
            let mut branch = live_branch(w).map(str::to_owned);
            if delete_branch && branch.is_none() {
                let remote = is_remote(w);
                let exists = remote
                    && !w.branch.is_empty()
                    && !w.repo_root.is_empty()
                    && base_has_commits(
                        std::path::Path::new(&w.repo_root),
                        &format!("refs/heads/{}", w.branch),
                    )
                    .unwrap_or(false);
                match branch_for_delete(None, &w.branch, remote, exists) {
                    BranchChoice::Recorded => branch = Some(w.branch.clone()),
                    BranchChoice::Live(b) => branch = Some(b),
                    BranchChoice::Skip => {
                        if remote {
                            msg::warn(&rm_unknown_branch_warning(&w.worktree));
                            delete_branch = false;
                        } else {
                            anyhow::bail!(
                                "cannot delete branch for {target_path}: Git did not provide a live branch"
                            );
                        }
                    }
                }
            }
            (
                w.worktree.clone(),
                branch.unwrap_or_default(),
                (!w.repo_root.is_empty()).then(|| w.repo_root.clone()),
                Some(w.tab_name.clone()).filter(|t| !t.is_empty()),
                Some(w.branch.clone()),
            )
        }
        [] => {
            // Not registered — accept a live linked worktree by path (the DB
            // is a cache; git is the source of truth).
            let p = std::path::Path::new(&target_path);
            match thegn_core::repo::main_worktree(p) {
                Some(r) if p.is_dir() && p.join(".git").is_file() => {
                    let b = unregistered_live_branch(p, delete_branch)?;
                    (
                        target_path.clone(),
                        b,
                        Some(r.to_string_lossy().into_owned()),
                        None,
                        None,
                    )
                }
                _ => {
                    return Err(anyhow::Error::new(super::NotFound(no_match_message(
                        target,
                        &candidates
                            .iter()
                            .filter_map(|row| live_branch(row).map(str::to_owned))
                            .collect::<Vec<_>>(),
                        &unreadable_roots,
                    ))));
                }
            }
        }
        many => {
            let paths: Vec<&str> = many.iter().map(|w| w.worktree.as_str()).collect();
            anyhow::bail!(
                "'{target}' is ambiguous — pass a path instead: {}{}",
                paths.join(", "),
                unreadable_note(&unreadable_roots)
            );
        }
    };

    let target_is_remote = remote_paths.contains(path.as_str());

    if delete_branch {
        let root_path = repo_root
            .as_deref()
            .map(std::path::PathBuf::from)
            .or_else(|| thegn_core::repo::main_worktree(std::path::Path::new(&path)));
        let (default_branch, main_checked_out) = match &root_path {
            Some(root) => {
                let (default_branch, main_checked_out) = delete_branch_guard_inputs(root)?;
                (Some(default_branch), main_checked_out)
            }
            None => (None, None),
        };
        check_branch_deletable(
            &branch,
            recorded_branch.as_deref(),
            default_branch.as_deref(),
            main_checked_out.as_deref(),
        )?;
    }

    let root_s = repo_root
        .or_else(|| {
            thegn_core::repo::main_worktree(std::path::Path::new(&path))
                .map(|p| p.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| path.clone());
    let root = std::path::PathBuf::from(&root_s);
    if root_s == path {
        return Err(crate::public_refusal(format!(
            "refusing to remove the main worktree: {path}"
        )));
    }
    refuse_foreign(&root, std::path::Path::new(&path))?;
    if !yes {
        let prompted_binding = if discard_sandbox {
            let binding = match crate::provider_git::bound_offline(cfg, &path) {
                Ok(crate::provider_git::OfflineBinding::Bound { sandbox }) => Some(sandbox),
                Ok(crate::provider_git::OfflineBinding::Unbound) => None,
                Ok(crate::provider_git::OfflineBinding::BoundUnknown) => {
                    return Err(crate::public_refusal(format!(
                        "cannot name the provider sandbox for {path}; pass --yes to confirm its discard"
                    )));
                }
                Err(error) => anyhow::bail!(
                    "cannot resolve the provider sandbox for {path} ({error:#}); pass --yes to confirm its discard"
                ),
            };
            Some(binding)
        } else {
            None
        };
        let sandbox_loss = prompted_binding
            .as_ref()
            .and_then(Option::as_deref)
            .map(|name| {
                format!(
                    "; discard sandbox {name} and lose any unpulled commits, synced files, or uncommitted changes"
                )
            })
            .unwrap_or_default();
        let local_loss = if discard_changes {
            "; discard uncommitted and untracked files in the checkout"
        } else {
            ""
        };
        let prompt = format!(
            "remove worktree {path} (branch {branch}{}){}{}?",
            if delete_branch {
                ", branch deleted"
            } else {
                ""
            },
            sandbox_loss,
            local_loss
        );
        // Without a TTY there's no way to answer the prompt — refuse (non-zero)
        // rather than silently no-op on a piped/scripted invocation that forgot
        // --yes; an interactive decline is a clean abort.
        require_rm_confirmation_tty(std::io::IsTerminal::is_terminal(&std::io::stdin()), &prompt)?;
        if !super::confirm(&prompt) {
            outln!("aborted");
            return Ok(());
        }
        if let Some(expected) = prompted_binding {
            let current = match crate::provider_git::bound_offline(cfg, &path) {
                Ok(crate::provider_git::OfflineBinding::Bound { sandbox }) => Some(sandbox),
                Ok(crate::provider_git::OfflineBinding::Unbound) => None,
                Ok(crate::provider_git::OfflineBinding::BoundUnknown) => {
                    return Err(crate::public_refusal(
                        "provider sandbox binding changed after confirmation; refusing removal",
                    ));
                }
                Err(error) => anyhow::bail!(
                    "cannot verify the provider sandbox binding after confirmation ({error:#}); refusing removal"
                ),
            };
            if current != expected {
                return Err(crate::public_refusal(
                    "provider sandbox binding changed after confirmation; refusing removal"
                ));
            }
        }
    }

    // This workspace label is passed to lifecycle hooks during teardown. It
    // also namespaces their persisted context, so a basename fallback must
    // not stand in for the DB-assigned identity when the slug store is broken.
    let workspace = removal_workspace_slug(&db, &root)?;
    // `--yes` controls only confirmation. Legacy `--force` retains its former
    // hook policy, while sandbox loss and local changes have separate choices.
    let mode = crate::worktree_lifecycle::mode_for_user(legacy_force, false);
    let (removed, message) = crate::worktree_lifecycle::destroy_one_with_file_sync_discard(
        cfg,
        &root,
        std::path::Path::new(&path),
        &branch,
        &workspace,
        false,
        delete_branch,
        mode,
        discard_sandbox,
        discard_changes,
        Some(&db),
    );
    if !removed {
        let recovery = rm_recovery_suffix(&message, yes, discard_sandbox, discard_changes);
        anyhow::bail!("{message}{recovery}");
    }

    // The post_destroy hooks ran after the path was freed, so a concurrent
    // create may own it by now: its registration is not ours to delete.
    if !target_is_remote && has_checkout(std::path::Path::new(&path)) {
        msg::warn(&format!(
            "a new worktree was created at {path} during the removal; its registration was kept"
        ));
    } else if let Err(e) = clear_removed_rows(&db, &root_s, &path, row_tab.as_deref()) {
        // The checkout is gone, so this is not a failed removal, but the stale
        // rows would bring the worktree back at the next launch.
        msg::warn(&format!(
            "removed {path}, but could not clear its registration: {e:#}; \
             run `thegn wt rm {path}` again to clear it"
        ));
    }

    if announce {
        outln!("{}", rm_success_line(&path, &message));
    }
    Ok(())
}

/// Drop every row of a removed worktree in one transaction, retrying a
/// transient lock. All or nothing: `wt rm` finds its target through the
/// worktree row, so losing that row while the tab groups survive would leave
/// nothing able to clear them.
fn clear_removed_rows(db: &Db, root: &str, path: &str, row_tab: Option<&str>) -> Result<()> {
    thegn_core::db::retry_transient(|| {
        db.transaction_immediate(|db| {
            db.del_worktree(path)?;
            // The matched row's OWN tab, never one rebuilt from the live
            // branch: a sibling worktree created as `feat-b` and later checked
            // out elsewhere still owns tab `app/feat-b`, and a branch-derived
            // name would delete it.
            if let Some(tab) = row_tab {
                db.del_worktree_for_tab(root, tab)?;
            }
            // Session id == the workspace repo path; key tab-group rows by
            // worktree path so a renamed display group can't leave a
            // resurrecting row behind.
            db.delete_tab_groups_for_worktree(root, path)
        })
    })
}

/// Printed before confirmation and teardown, so it must not claim either ran.
fn rm_unknown_branch_warning(path: &str) -> String {
    format!("branch unknown for {path}; the branch will be kept")
}

pub(crate) fn require_rm_confirmation_tty(has_tty: bool, prompt: &str) -> Result<()> {
    if !has_tty {
        return Err(crate::public_refusal(format!(
            "{prompt} refusing without a TTY — pass --yes to confirm"
        )));
    }
    Ok(())
}

fn rm_recovery_suffix(
    message: &str,
    yes: bool,
    discard_sandbox: bool,
    discard_changes: bool,
) -> String {
    if !discard_changes && message.contains("modified or untracked files") {
        return "; to discard local changes, retry with --discard-changes".to_string();
    }
    if discard_sandbox || !rm_refusal_needs_discard(message) {
        return String::new();
    }
    if yes {
        "; to accept sandbox loss, retry with --discard-sandbox".to_string()
    } else {
        "; to accept sandbox loss, retry with --discard-sandbox and confirm, or pass --yes --discard-sandbox".to_string()
    }
}

fn rm_success_line(path: &str, teardown_message: &str) -> String {
    if teardown_message.contains("already gone") {
        let details = teardown_message
            .strip_prefix("removed; ")
            .unwrap_or(teardown_message);
        format!("removed {path}; {details}")
    } else {
        format!("removed {path}")
    }
}

fn rm_refusal_needs_discard(message: &str) -> bool {
    if message.contains("identity or presence is uncertain") {
        return false;
    }
    message.contains("provider sync")
        || (message.contains("sandbox")
            && (message.contains("pull")
                || message.contains("uncommitted")
                || message.contains("dirty-state")
                || message.contains("cleanliness")
                || message.contains("cannot tell whether")))
}

fn removal_workspace_slug(db: &Db, root: &std::path::Path) -> Result<String> {
    db.repo_slug_lookup(&root.to_string_lossy())
        .context("cannot resolve the repository identity; refusing worktree removal")?
        .ok_or_else(|| {
            anyhow::anyhow!("repository identity is not registered; refusing worktree removal")
        })
}

#[cfg(test)]
mod dev_env_daemon_tests {
    use super::{Config, dev_env_daemon_refusal, env_dropped_by_channel};
    use thegn_core::channel::Channel;

    #[test]
    fn dev_env_daemon_refusal_table() {
        // (cli_allows, needs_dev, daemon, refuses)
        let rows: [(bool, bool, Option<&str>, bool); 8] = [
            (true, true, Some("stable"), true),
            (true, true, Some("dev"), false),
            (true, true, None, false),
            (true, true, Some("future-channel"), false),
            // A local env never needs dev, so it never refuses.
            (true, false, Some("stable"), false),
            (true, false, None, false),
            // A stable CLI has already dropped the env itself.
            (false, true, Some("stable"), false),
            (false, false, Some("stable"), false),
        ];
        for (cli_allows, needs_dev, daemon, refuses) in rows {
            let got = dev_env_daemon_refusal("m0", cli_allows, needs_dev, daemon);
            assert_eq!(
                got.is_err(),
                refuses,
                "{cli_allows} {needs_dev} {daemon:?}: {got:?}"
            );
            if let Err(msg) = got {
                assert!(msg.contains("[env.m0]"), "{msg}");
                assert!(msg.contains("THEGN_CHANNEL=dev"), "{msg}");
                assert!(msg.contains("thegn daemon stop"), "{msg}");
            }
        }
    }

    #[test]
    fn env_dropped_by_channel_matches_the_stable_clamp() {
        let cfg: Config = toml::from_str(
            "[env.box]\nplacement = \"ssh\"\n\n[env.pod]\nplacement = \"k8s\"\n\n[env.m0]\nplacement = \"provider\"\n\n[env.here]\nplacement = \"local\"\n\n[env.spr]\nplacement = \"provider\"\n[env.spr.provider]\nprovider = \"sprites\"\n\n[env.vsb]\nplacement = \"provider\"\n[env.vsb.provider]\nprovider = \"vercel\"\n",
        )
        .expect("config parses");
        // Remote offload is stable (THE-2633): no env is dropped by channel.
        assert!(!env_dropped_by_channel(&cfg, "box", Channel::Stable));
        assert!(!env_dropped_by_channel(&cfg, "pod", Channel::Stable));
        assert!(!env_dropped_by_channel(&cfg, "m0", Channel::Stable));
        assert!(!env_dropped_by_channel(&cfg, "here", Channel::Stable));
        assert!(!env_dropped_by_channel(&cfg, "missing", Channel::Stable));
        // Sprites and Vercel graduated to stable: no dev-daemon refusal.
        assert!(!env_dropped_by_channel(&cfg, "spr", Channel::Stable));
        assert!(!env_dropped_by_channel(&cfg, "vsb", Channel::Stable));
        for name in ["box", "pod", "m0", "here", "spr", "vsb"] {
            assert!(!env_dropped_by_channel(&cfg, name, Channel::Dev), "{name}");
        }
    }
}

#[cfg(test)]
mod rm_tests {
    use super::*;
    use thegn_core::store::WorkspaceStore;

    fn rm_fixture() -> (
        crate::testenv::IsolatedState,
        tempfile::TempDir,
        Db,
        Config,
        std::path::PathBuf,
        String,
    ) {
        let state = crate::testenv::IsolatedState::new();
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("repo");
        let worktree = base.path().join("feature");
        std::fs::create_dir_all(&root).unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.name", "test"],
            &["config", "user.email", "test@example.invalid"],
            &["config", "commit.gpgsign", "false"],
            &["commit", "--allow-empty", "-q", "-m", "base"],
        ] {
            assert!(thegn_core::util::git_ok(&root, args));
        }
        let worktree_s = worktree.to_string_lossy().into_owned();
        assert!(thegn_core::util::git_ok(
            &root,
            &["worktree", "add", "-q", "-b", "feature", &worktree_s]
        ));
        let db = Db::open().unwrap();
        let root_s = root.to_string_lossy().into_owned();
        db.slug_for_repo(&root_s, "repo").unwrap();
        db.put_worktree(
            "repo/feature",
            &root_s,
            &worktree_s,
            "feature",
            Some("local"),
            None,
        )
        .unwrap();
        db.set_worktree_env(&worktree_s, "box").unwrap();
        let cfg: Config = toml::from_str(
            "[sandbox]\ndefault_env = 'box'\n[env.box]\nplacement = 'provider'\n[env.box.provider]\nprovider = 'sprites'\nid = 'tg-a'\nexec_command = ['true']\n",
        )
        .expect("provider config parses");
        (state, base, db, cfg, worktree, worktree_s)
    }

    fn rm_local_fixture() -> (
        crate::testenv::IsolatedState,
        tempfile::TempDir,
        Db,
        Config,
        std::path::PathBuf,
        String,
    ) {
        let state = crate::testenv::IsolatedState::new();
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("repo");
        let worktree = base.path().join("feature");
        std::fs::create_dir_all(&root).unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.name", "test"],
            &["config", "user.email", "test@example.invalid"],
            &["config", "commit.gpgsign", "false"],
            &["commit", "--allow-empty", "-q", "-m", "base"],
        ] {
            assert!(thegn_core::util::git_ok(&root, args));
        }
        let worktree_s = worktree.to_string_lossy().into_owned();
        assert!(thegn_core::util::git_ok(
            &root,
            &["worktree", "add", "-q", "-b", "feature", &worktree_s]
        ));
        std::fs::write(worktree.join("notes.txt"), "keep me").unwrap();
        let db = Db::open().unwrap();
        let root_s = root.to_string_lossy().into_owned();
        db.slug_for_repo(&root_s, "repo").unwrap();
        db.put_worktree(
            "repo/feature",
            &root_s,
            &worktree_s,
            "feature",
            Some("local"),
            None,
        )
        .unwrap();
        (
            state, base, db, Config::default(), worktree, worktree_s
        )
    }

    #[test]
    fn rm_yes_discard_sandbox_keeps_local_untracked_files() {
        let (_state, _base, db, cfg, worktree, worktree_s) = rm_local_fixture();
        let error = run_with_config(
            &cfg,
            Action::Rm {
                target: worktree_s.clone(),
                delete_branch: false,
                yes: true,
                discard_sandbox: true,
                discard_changes: false,
                force: false,
            },
            std::path::Path::new("/tmp/thegn.toml"),
        )
        .expect_err("sandbox discard must not remove local untracked files")
        .to_string();

        assert!(error.contains("--discard-changes"), "{error}");
        assert_eq!(
            std::fs::read_to_string(worktree.join("notes.txt")).unwrap(),
            "keep me"
        );
        assert!(db
            .worktrees()
            .unwrap()
            .iter()
            .any(|row| row.worktree == worktree_s));
    }

    #[test]
    fn rm_discard_changes_removes_local_untracked_files() {
        let (_state, _base, db, cfg, worktree, worktree_s) = rm_local_fixture();
        run_with_config(
            &cfg,
            Action::Rm {
                target: worktree_s.clone(),
                delete_branch: false,
                yes: true,
                discard_sandbox: false,
                discard_changes: true,
                force: false,
            },
            std::path::Path::new("/tmp/thegn.toml"),
        )
        .expect("explicit local discard removes the dirty worktree");

        assert!(!worktree.exists());
        assert!(db
            .worktrees()
            .unwrap()
            .iter()
            .all(|row| row.worktree != worktree_s));
    }

    /// A registry write that fails after the checkout is gone must leave the
    /// whole registration, so running the command again can finish the job.
    #[test]
    fn rm_retry_clears_rows_left_by_a_failed_registry_cleanup() {
        let (_state, base, db, cfg, worktree, worktree_s) = rm_local_fixture();
        std::fs::remove_file(worktree.join("notes.txt")).unwrap();
        let root_s = base.path().join("repo").to_string_lossy().into_owned();
        db.put_tab_group(
            &root_s,
            &thegn_core::models::TabGroupRow {
                name: "repo/feature".into(),
                kind: "branch".into(),
                worktree: worktree_s.clone(),
                ordinal: 0,
                active_tab: 0,
            },
        )
        .unwrap();
        let raw = rusqlite::Connection::open(thegn_core::db::state_db_path()).unwrap();
        raw.execute_batch(
            "CREATE TRIGGER fail_tab_groups BEFORE DELETE ON tab_groups \
             BEGIN SELECT RAISE(ABORT, 'injected'); END;",
        )
        .unwrap();

        rm_with(&cfg, &worktree_s, false, true, false, false, false, false)
            .expect("the checkout itself was removed");
        assert!(!worktree.exists());

        raw.execute_batch("DROP TRIGGER fail_tab_groups").unwrap();
        rm_with(&cfg, &worktree_s, false, true, false, false, false, false)
            .expect("a second rm still finds the row and clears it");
        assert!(db.worktree_record(&worktree_s).unwrap().is_none());
        assert!(db.groups_for_session(&root_s).unwrap().is_empty());
    }

    #[test]
    fn rm_keeps_the_registration_of_a_worktree_recreated_during_post_destroy() {
        let (_state, base, db, mut cfg, worktree, worktree_s) = rm_local_fixture();
        std::fs::remove_file(worktree.join("notes.txt")).unwrap();
        let root_s = base.path().join("repo").to_string_lossy().into_owned();
        // Stands in for a concurrent `wt new` taking the freed path.
        cfg.hooks.post_destroy = vec![thegn_core::hooks::HookEntry::Command(format!(
            "git -C {} worktree add -q {} feature",
            thegn_core::util::sh_quote(&root_s),
            thegn_core::util::sh_quote(&worktree_s),
        ))];

        rm_with(&cfg, &worktree_s, false, true, false, false, false, false).unwrap();

        assert!(
            worktree.join(".git").exists(),
            "hook recreated the checkout"
        );
        assert!(
            db.worktree_record(&worktree_s).unwrap().is_some(),
            "the new worktree lost its registration"
        );
    }

    #[test]
    fn rm_recovery_advice_preserves_the_refusal_and_matches_the_flags() {
        let refusal = "could not pull sandbox sandbox-a; nothing was destroyed";
        assert_eq!(
            rm_recovery_suffix(refusal, true, false, false),
            "; to accept sandbox loss, retry with --discard-sandbox"
        );
        assert_eq!(
            rm_recovery_suffix(refusal, false, false, false),
            "; to accept sandbox loss, retry with --discard-sandbox and confirm, or pass --yes --discard-sandbox"
        );
        assert!(rm_recovery_suffix("pre-destroy hook failed", true, false, false).is_empty());
        assert!(rm_recovery_suffix(refusal, true, true, false).is_empty());
        let file_sync = "provider sync box: provider sync journal baseline is unreadable";
        assert_eq!(
            rm_recovery_suffix(file_sync, true, false, false),
            "; to accept sandbox loss, retry with --discard-sandbox"
        );
        let uncertain = "could not prove whether worktree's sandbox is present after the pull failed; nothing was destroyed because sandbox identity or presence is uncertain";
        assert!(rm_recovery_suffix(uncertain, true, false, false).is_empty());
        assert_eq!(
            rm_recovery_suffix(
                "contains modified or untracked files, use --force to delete it",
                true,
                false,
                false,
            ),
            "; to discard local changes, retry with --discard-changes"
        );
        assert!(rm_recovery_suffix(
            "contains modified or untracked files, use --force to delete it",
            true,
            false,
            true,
        )
        .is_empty());
    }

    #[test]
    fn rm_force_alias_preserves_legacy_forced_removal_behavior() {
        assert_eq!(
            rm_action_policy(true, false, false, false),
            (true, false, false, false)
        );
        assert_eq!(
            rm_action_policy(true, true, false, false),
            (true, true, true, false)
        );
        assert_eq!(
            rm_action_policy(true, false, true, false),
            (true, false, false, true)
        );
        assert_eq!(
            rm_action_policy(false, false, false, true),
            (true, true, true, true)
        );
        assert!(rm_force_warning().contains("--yes --discard-sandbox --discard-changes"));
    }

    #[test]
    fn program_new_empty_repo_filters_return_public_usage_refusal_before_db_access() {
        for repos in ["", ","] {
            let error = run_with_config(
                &Config::default(),
                Action::New {
                    name: Some("feature".to_string()),
                    batch: None,
                    repo: None,
                    base: None,
                    env: None,
                    profile: None,
                    program: Some("example-program".to_string()),
                    repos: Some(repos.to_string()),
                    from_issue: None,
                    account: None,
                    exact_branch: false,
                    json: false,
                    folder: None,
                },
                std::path::Path::new("/tmp/thegn.toml"),
            )
            .expect_err("command dispatch must refuse before opening the project DB");

            assert_eq!(
                crate::user_error_message(&error),
                "--repos needs at least one member name"
            );
        }
    }

    #[test]
    fn wt_rm_no_tty_no_force_exits_nonzero() {
        let error = require_rm_confirmation_tty(false, "remove worktree /srv/work/feature?")
            .expect_err("wt rm without --force must refuse without a TTY");
        assert!(error.to_string().contains("refusing without a TTY"));
        assert!(error.to_string().contains("pass --yes to confirm"));
        assert!(error.downcast_ref::<crate::PublicRefusal>().is_some());
    }

    #[test]
    fn rm_success_reports_provider_confirmed_absence() {
        assert_eq!(
            rm_success_line(
                "/wt/a",
                "removed; sandbox sprite-a is already gone; nothing was lost"
            ),
            "removed /wt/a; sandbox sprite-a is already gone; nothing was lost"
        );
        assert_eq!(rm_success_line("/wt/a", "removed"), "removed /wt/a");
    }

    #[test]
    fn rm_yes_preserves_checkout_and_row_after_file_sync_failure() {
        let (_state, _base, db, cfg, worktree, worktree_s) = rm_fixture();
        let teardown =
            crate::worktree_lifecycle::teardown_fixture::ProviderTeardownOverride::install(
                &worktree,
                Err("provider sync journal baseline is unreadable".into()),
                Ok((Vec::new(), false)),
                Ok(crate::agent_teardown::Teardown::Destroyed {
                    name: "tg-a".into(),
                }),
            );

        let error = rm_with(&cfg, &worktree_s, false, true, false, false, false, false)
            .expect_err("--yes alone must refuse the failed provider file pull")
            .to_string();

        assert!(error.contains("provider sync box"), "{error}");
        assert!(error.contains("--discard-sandbox"), "{error}");
        assert_eq!(teardown.destroy_calls(), 0);
        assert!(worktree.exists());
        assert!(
            db.worktrees()
                .unwrap()
                .iter()
                .any(|row| row.worktree == worktree_s)
        );
    }

    #[test]
    fn rm_yes_discard_removes_checkout_and_row_after_file_sync_failure() {
        let (_state, _base, db, cfg, worktree, worktree_s) = rm_fixture();
        let teardown =
            crate::worktree_lifecycle::teardown_fixture::ProviderTeardownOverride::install(
                &worktree,
                Err("provider sync journal baseline is unreadable".into()),
                Ok((Vec::new(), false)),
                Ok(crate::agent_teardown::Teardown::Destroyed {
                    name: "tg-a".into(),
                }),
            );

        rm_with(&cfg, &worktree_s, false, true, true, false, false, false)
            .expect("explicit discard authorizes the completed file pull failure");

        assert_eq!(teardown.destroy_calls(), 1);
        assert!(!worktree.exists());
        assert!(
            !db.worktrees()
                .unwrap()
                .iter()
                .any(|row| row.worktree == worktree_s)
        );
    }

    #[test]
    fn rm_yes_removes_confirmed_absence_without_destroying_sandbox() {
        let (_state, _base, db, cfg, worktree, worktree_s) = rm_fixture();
        let teardown =
            crate::worktree_lifecycle::teardown_fixture::ProviderTeardownOverride::install(
                &worktree,
                Err("provider sync pull failed".into()),
                Ok((vec!["sandbox tg-a is already gone".into()], true)),
                Ok(crate::agent_teardown::Teardown::Destroyed {
                    name: "tg-a".into(),
                }),
            );

        rm_with(&cfg, &worktree_s, false, true, false, false, false, false)
            .expect("confirmed provider absence permits cleanup under --yes");

        assert_eq!(teardown.destroy_calls(), 0);
        assert!(!worktree.exists());
        assert!(
            !db.worktrees()
                .unwrap()
                .iter()
                .any(|row| row.worktree == worktree_s)
        );
        assert_eq!(
            rm_success_line(
                &worktree_s,
                "removed; sandbox tg-a is already gone; nothing was lost"
            ),
            format!("removed {worktree_s}; sandbox tg-a is already gone; nothing was lost")
        );
    }

    #[test]
    fn removal_identity_fails_closed_when_slug_store_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("slugs.sqlite");
        let db = Db::open_at(&path).unwrap();
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch("DROP TABLE repo_slugs")
            .unwrap();

        let error = removal_workspace_slug(&db, std::path::Path::new("/r/app"))
            .unwrap_err()
            .to_string();

        assert!(error.contains("refusing worktree removal"), "{error}");
    }

    #[test]
    fn removal_identity_does_not_claim_an_unregistered_slug() {
        let db = Db::open_memory().unwrap();

        let error = removal_workspace_slug(&db, std::path::Path::new("/r/app"))
            .unwrap_err()
            .to_string();

        assert!(error.contains("refusing worktree removal"), "{error}");
        assert_eq!(db.repo_slug_lookup("/r/app").unwrap(), None);
    }

    #[test]
    fn forced_remote_removal_uses_recorded_branch_without_live_probe() {
        let row = thegn_core::models::WorktreeRow {
            worktree: "/tmp/worktree".into(),
            branch: "tg/feature".into(),
            agent: String::new(),
            created_at: 0,
            repo_root: "/tmp/repo".into(),
            tab_name: String::new(),
            session_name: String::new(),
            location: thegn_core::remote::GitLoc::remote_db_string(
                "user@unreachable.invalid",
                22,
                false,
                "/tmp/worktree",
            ),
            position: 0,
            sandbox_backend: None,
            observed_backend: None,
            folder_id: None,
            env_name: None,
            sandbox_profile: None,
        };

        assert!(
            thegn_core::remote::GitLoc::from_db(&row.worktree, Some(&row.location)).is_remote()
        );
        assert!(!should_observe_remote_rows(true, false));
        assert!(should_observe_remote_rows(false, false));
        assert!(recorded_remote_branch_matches(
            &row,
            "feature",
            "tg/feature",
            None,
            true
        ));
        assert!(!recorded_remote_branch_matches(
            &row,
            "tg/feature",
            "tg/feature",
            None,
            false
        ));
        assert!(recorded_remote_branch_matches(
            &row,
            "tg/feature",
            "tg/feature",
            Some("tg/feature"),
            false
        ));
    }

    fn rm_test_row(path: &str, branch: &str, remote: bool) -> thegn_core::models::WorktreeRow {
        thegn_core::models::WorktreeRow {
            worktree: path.into(),
            branch: branch.into(),
            agent: String::new(),
            created_at: 0,
            repo_root: "/tmp/repo".into(),
            tab_name: String::new(),
            session_name: String::new(),
            location: if remote {
                thegn_core::remote::GitLoc::remote_db_string("example-host", 22, false, path)
            } else {
                String::new()
            },
            position: 0,
            sandbox_backend: None,
            observed_backend: None,
            folder_id: None,
            env_name: None,
            sandbox_profile: None,
        }
    }

    #[test]
    fn resolver_selects_local_short_match_over_remote_exact_and_skips_remote_reads() {
        let local = rm_test_row("/tmp/local", "", false);
        let remote = rm_test_row("/tmp/remote", "fix-one", true);
        let rows = [local, remote];
        let local_hit = local_rm_hit(
            false,
            [Some("tg/fix-one")].into_iter(),
            "fix-one",
            "tg/fix-one",
        );
        let mut remote_reads = 0;
        let mut remote_observations = std::collections::HashMap::new();
        observe_remote_rows_if_needed(false, local_hit, &["remote"], |_| {
            remote_reads += 1;
            remote_observations.insert("/tmp/remote", Some("fix-one"));
        });
        let selected = resolve_rm_matches(
            &rows,
            "fix-one",
            "tg/fix-one",
            |row| {
                if row.worktree == "/tmp/local" {
                    Some("tg/fix-one")
                } else {
                    remote_observations
                        .get(row.worktree.as_str())
                        .copied()
                        .flatten()
                }
            },
            |row| !row.location.is_empty(),
            false,
        );

        assert_eq!(remote_reads, 0);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].worktree, "/tmp/local");
    }

    #[test]
    fn legacy_force_keeps_offline_remote_exact_precedence_over_local_short_match() {
        let local = rm_test_row("/tmp/local", "", false);
        let remote = rm_test_row("/tmp/remote", "fix-one", true);
        let rows = [local, remote];
        let selected = resolve_rm_matches(
            &rows,
            "fix-one",
            "tg/fix-one",
            |_| Option::<&str>::None,
            |row| !row.location.is_empty(),
            true,
        );

        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].worktree, "/tmp/remote");
    }

    #[test]
    fn resolver_probes_each_row_once() {
        let local = rm_test_row("/tmp/local", "", false);
        let remote = rm_test_row("/tmp/remote", "other", true);
        let rows = [local, remote];
        for legacy_force in [false, true] {
            let live_calls = std::cell::Cell::new(0);
            let remote_calls = std::cell::Cell::new(0);
            let selected = resolve_rm_matches(
                &rows,
                "missing",
                "tg/missing",
                |_| {
                    live_calls.set(live_calls.get() + 1);
                    Option::<&str>::None
                },
                |row| {
                    remote_calls.set(remote_calls.get() + 1);
                    !row.location.is_empty()
                },
                legacy_force,
            );

            assert!(selected.is_empty(), "legacy_force={legacy_force}");
            assert_eq!(live_calls.get(), rows.len(), "legacy_force={legacy_force}");
            assert_eq!(
                remote_calls.get(),
                rows.len(),
                "legacy_force={legacy_force}"
            );
        }
    }

    #[test]
    fn path_match_prefers_raw_path_without_canonicalizing_rows() {
        let row = rm_test_row("/tmp/local", "", false);
        let rows = [row];
        let calls = std::cell::Cell::new(0);
        let found = find_registered_path_match_with(&rows, "/tmp/local", "/tmp/local", |_| {
            calls.set(calls.get() + 1);
            None
        });
        assert_eq!(found.map(|row| row.worktree.as_str()), Some("/tmp/local"));
        assert_eq!(calls.get(), 0);

        let linked = rm_test_row("/tmp/link", "", false);
        let rows = [linked];
        let found = find_registered_path_match_with(&rows, "/tmp/real", "/tmp/real", |path| {
            if path == "/tmp/link" {
                Some("/tmp/real".to_string())
            } else {
                None
            }
        });
        assert_eq!(found.map(|row| row.worktree.as_str()), Some("/tmp/link"));
    }

    #[test]
    fn path_match_keeps_first_row_when_alias_and_raw_spelling_compete() {
        let mut alias = rm_test_row("/tmp/link", "alias-branch", false);
        alias.repo_root = "/tmp/alias-repo".into();
        alias.tab_name = "alias-tab".into();
        let raw = rm_test_row("/tmp/real", "raw-branch", false);
        let rows = [alias, raw];

        let found = find_registered_path_match_with(&rows, "/tmp/real", "/tmp/real", |path| {
            (path == "/tmp/link").then(|| "/tmp/real".to_string())
        });

        let found = found.expect("the earlier alias row must win");
        assert_eq!(found.worktree, "/tmp/link");
        assert_eq!(found.branch, "alias-branch");
        assert_eq!(found.repo_root, "/tmp/alias-repo");
        assert_eq!(found.tab_name, "alias-tab");
    }

    #[test]
    fn local_short_name_match_skips_remote_reads() {
        // `wt rm fix-one` matches local `tg/fix-one` via the branch_prefix
        // fallback; that must short-circuit the live remote reads.
        let local = [Some("main"), Some("tg/fix-one"), None];
        assert!(local_rm_hit(
            false,
            local.iter().copied(),
            "fix-one",
            "tg/fix-one"
        ));
        assert!(!should_observe_remote_rows(
            false,
            local_rm_hit(false, local.iter().copied(), "fix-one", "tg/fix-one")
        ));
        assert!(local_rm_hit(
            false,
            [Some("fix-one")].into_iter(),
            "fix-one",
            "tg/fix-one"
        ));
        assert!(!local_rm_hit(
            false,
            [Some("main"), None].into_iter(),
            "fix-one",
            "tg/fix-one"
        ));
        assert!(local_rm_hit(true, std::iter::empty(), "x", "tg/x"));
    }

    #[test]
    fn unknown_branch_warning_names_matched_path_and_leaves_sandbox_outcome_to_lifecycle() {
        let warning = rm_unknown_branch_warning("/srv/work/feature");
        assert_eq!(
            warning,
            "branch unknown for /srv/work/feature; the branch will be kept"
        );
        assert!(!warning.contains("torn down"));
        assert!(!warning.contains("sandbox"));
        let success = rm_success_line("/srv/work/feature", "removed");
        assert_eq!(success, "removed /srv/work/feature");
        assert!(!success.contains("sandbox"));
    }

    #[test]
    fn empty_repos_filter_is_a_usage_error() {
        for raw in ["", ",", " , ,"] {
            let err = parse_repos_filter(Some(raw)).unwrap_err().to_string();
            assert!(
                err.contains("--repos needs at least one member name"),
                "{raw:?}: {err}"
            );
        }
        assert_eq!(parse_repos_filter(None).unwrap(), None);
        assert_eq!(
            parse_repos_filter(Some(" api, ,web ")).unwrap(),
            Some(vec!["api".to_string(), "web".to_string()])
        );
    }

    #[test]
    fn delete_branch_refuses_when_live_branch_differs_from_recorded() {
        let err = check_branch_deletable("main", Some("tg/x"), Some("main"), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("tg/x") && err.contains("main"), "{err}");
        assert!(err.contains("refusing --delete-branch"), "{err}");
    }

    #[test]
    fn delete_branch_never_touches_default_or_main_worktree_branch() {
        // Even when recorded == live (or unrecorded), the default branch and
        // the branch the main worktree holds are never force-deleted here.
        assert!(check_branch_deletable("main", Some("main"), Some("main"), None).is_err());
        assert!(check_branch_deletable("trunk", None, Some("main"), Some("trunk")).is_err());
        assert!(check_branch_deletable("tg/x", Some("tg/x"), Some("main"), Some("main")).is_ok());
        assert!(check_branch_deletable("tg/x", None, None, None).is_ok());
    }

    fn guard_repo(dir: &std::path::Path) {
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "test@example.invalid"],
            &["config", "user.name", "test"],
            &["config", "commit.gpgsign", "false"],
            &["commit", "--allow-empty", "-q", "-m", "init"],
        ] {
            assert!(thegn_core::util::git_ok(dir, args));
        }
    }

    #[test]
    fn delete_branch_guard_inputs_refuse_when_git_cannot_answer() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let err = delete_branch_guard_inputs(dir.path())
            .unwrap_err()
            .to_string();
        assert!(err.contains("refusing --delete-branch"), "{err}");
    }

    #[test]
    fn delete_branch_guard_inputs_report_default_and_main_checkout() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        guard_repo(dir.path());
        assert_eq!(
            delete_branch_guard_inputs(dir.path()).unwrap(),
            ("main".to_string(), Some("main".to_string()))
        );
        assert!(thegn_core::util::git_ok(
            dir.path(),
            &["checkout", "-q", "--detach", "HEAD"]
        ));
        assert_eq!(
            delete_branch_guard_inputs(dir.path()).unwrap().1,
            None,
            "a detached main worktree has no checked-out branch"
        );
    }

    #[test]
    fn branch_for_delete_table() {
        use BranchChoice::{Live, Recorded, Skip};
        assert_eq!(
            branch_for_delete(Some("a"), "b", true, true),
            Live("a".into())
        );
        assert_eq!(branch_for_delete(None, "b", true, true), Recorded);
        assert_eq!(branch_for_delete(None, "b", true, false), Skip);
        assert_eq!(branch_for_delete(None, "", true, true), Skip);
        assert_eq!(branch_for_delete(None, "b", false, true), Skip);
    }

    #[test]
    fn recorded_branch_local_ref_probe() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        guard_repo(dir.path());
        assert!(thegn_core::util::git_ok(
            dir.path(),
            &["-c", "commit.gpgsign=false", "branch", "tg/x"]
        ));
        assert!(base_has_commits(dir.path(), "refs/heads/tg/x").unwrap());
        assert!(!base_has_commits(dir.path(), "refs/heads/tg/nope").unwrap());
    }

    #[test]
    fn base_has_commits_tells_missing_from_unreadable() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        guard_repo(dir.path());
        assert!(base_has_commits(dir.path(), "main").unwrap());
        assert!(!base_has_commits(dir.path(), "no-such-branch").unwrap());

        let plain = tempfile::tempdir_in("/tmp").unwrap();
        let err = base_has_commits(plain.path(), "main")
            .unwrap_err()
            .to_string();
        assert!(err.contains("could not verify base 'main'"), "{err}");
    }

    #[test]
    fn base_has_commits_requires_empty_stderr_for_missing_base() {
        use thegn_core::git_run::{GitOutcome, GitTextError};

        assert!(base_is_absent(&GitTextError::Failed(GitOutcome::Exit {
            code: Some(1),
            stderr_tail: String::new(),
        })));
        assert!(!base_is_absent(&GitTextError::Failed(GitOutcome::Exit {
            code: Some(1),
            stderr_tail: "repository error".to_string(),
        })));
    }

    #[test]
    fn folder_branch_probe_reports_git_failure_instead_of_detached_fallback() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let error = resolve_folder_branch(dir.path()).unwrap_err().to_string();
        assert!(
            error.contains("could not read the worktree branch"),
            "{error}"
        );
        assert!(error.contains("Git"), "{error}");
    }

    #[test]
    fn unregistered_live_branch_refuses_delete_when_the_branch_is_unreadable_or_detached() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        guard_repo(dir.path());
        assert_eq!(unregistered_live_branch(dir.path(), true).unwrap(), "main");
        assert_eq!(unregistered_live_branch(dir.path(), false).unwrap(), "main");

        assert!(thegn_core::util::git_ok(
            dir.path(),
            &["checkout", "-q", "--detach", "HEAD"]
        ));
        let err = unregistered_live_branch(dir.path(), true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("detached HEAD"), "{err}");
        assert_eq!(unregistered_live_branch(dir.path(), false).unwrap(), "");

        let plain = tempfile::tempdir_in("/tmp").unwrap();
        let err = unregistered_live_branch(plain.path(), true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("could not read the live branch"), "{err}");
        assert_eq!(unregistered_live_branch(plain.path(), false).unwrap(), "");
    }

    #[test]
    fn no_match_message_lists_live_branches_and_unreadable_roots() {
        let msg = no_match_message(
            "feat-x",
            &["b".into(), "a".into(), "a".into()],
            &["/gone".into()],
        );
        assert!(msg.contains("live branches: a, b"), "{msg}");
        assert!(msg.contains("could not read repositories: /gone"), "{msg}");
        assert!(no_match_message("t", &[], &[]).contains("none"));
    }
}

#[cfg(test)]
mod from_issue_tests {
    use super::{
        fetch_issue_error_message, is_linear_issue_key, resolve_issue_branch_runtime,
        resolve_issue_branch_with,
    };
    use thegn_core::config::Config;

    #[test]
    fn from_issue_without_tracker_names_skipped_plugin_providers() {
        let root = tempfile::tempdir().unwrap();
        let error = resolve_issue_branch_with(
            &Config::default(),
            root.path(),
            "THE-1",
            None,
            &["demo (Demo)".to_owned()],
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("no issue tracker configured"), "{error}");
        assert!(error.contains("demo (Demo)"), "{error}");
        assert!(
            error.contains("only available in the running thegn UI"),
            "{error}"
        );
    }

    #[test]
    fn from_issue_without_tracker_or_plugins_keeps_the_old_refusal() {
        let root = tempfile::tempdir().unwrap();
        let error = resolve_issue_branch_with(&Config::default(), root.path(), "THE-1", None, &[])
            .unwrap_err()
            .to_string();

        assert_eq!(
            error,
            "no issue tracker configured (set [issues] providers/accounts)"
        );
    }

    #[test]
    fn from_issue_fetch_failure_keeps_old_text_without_plugin_providers() {
        assert_eq!(
            fetch_issue_error_message("THE-1", "offline", &[]),
            "fetch issue THE-1: offline"
        );
    }

    #[test]
    fn only_linear_team_number_keys_use_team_inference() {
        assert!(is_linear_issue_key("THE-123"));
        assert!(is_linear_issue_key("team9-12"));
        assert!(!is_linear_issue_key("550e8400-e29b-41d4-a716-446655440000"));
        assert!(!is_linear_issue_key("THE-one"));
    }

    #[test]
    fn ambiguous_fetch_error_suggests_account_selection() {
        assert_eq!(
            fetch_issue_error_message("linear:THE-1", "issue id ambiguous across accounts", &[]),
            concat!(
                "fetch issue linear:THE-1: issue id ambiguous across accounts; ",
                "rerun with --account <name>"
            )
        );
    }

    #[test]
    fn from_issue_fetch_failure_names_skipped_plugin_providers() {
        let error = fetch_issue_error_message(
            "THE-1",
            "offline",
            &["demo (Demo)".to_owned(), "multi (First)".to_owned()],
        );

        assert_eq!(
            error,
            "fetch issue THE-1: offline; plugin issue provider(s) demo (Demo), multi (First) are only available in the running thegn UI"
        );
    }

    #[test]
    fn issue_fetch_runtime_is_current_thread() {
        let runtime = resolve_issue_branch_runtime().unwrap();
        assert!(matches!(
            runtime.handle().runtime_flavor(),
            tokio::runtime::RuntimeFlavor::CurrentThread
        ));
    }

    #[test]
    fn from_issue_accepts_an_explicit_account() {
        use clap::Parser;

        assert!(
            crate::Cli::try_parse_from([
                "thegn",
                "wt",
                "new",
                "--from-issue",
                "linear:THE-1",
                "--account",
                "work",
            ])
            .is_ok()
        );
    }
}

#[cfg(test)]
mod folder_tests {
    use super::{
        FolderSource, NewOptions, WorktreeCreateOptions, check_folder_fileable,
        clear_folder_if_registered, create_and_register, effective_folder, exact_branch_name,
        file_registered_worktree, folder_key, new_core, register_and_file_worktree,
        retry_creation_folder_filing, validate_folder_name,
    };
    use thegn_core::config::Config;
    use thegn_core::db::Db;
    use thegn_core::store::WorkspaceStore;

    fn parse(args: &[&str]) -> Result<crate::Cli, clap::Error> {
        use clap::Parser;
        crate::Cli::try_parse_from(args)
    }

    fn db() -> Db {
        Db::open_memory().unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn raw_worktree_path_cannot_clear_a_lossy_database_key_collision() {
        use std::os::unix::ffi::OsStringExt;

        let base = tempfile::tempdir().unwrap();
        let raw = base
            .path()
            .join(std::ffi::OsString::from_vec(b"wt-\xff".to_vec()));
        let replacement = base.path().join("wt-\u{fffd}");
        let raw_key = raw.to_string_lossy().into_owned();
        let replacement_key = folder_key(&replacement).unwrap();
        assert_eq!(raw_key, replacement_key);
        assert!(folder_key(&raw).is_err());

        let db = db();
        db.put_workspace("/repo", "repo", "dir").unwrap();
        let folder_id = db.ensure_folder("/repo", "Review", "repo", "dir").unwrap();
        db.put_worktree(
            "repo/wt",
            "/repo",
            &replacement_key,
            "main",
            None,
            Some(folder_id),
        )
        .unwrap();

        // The raw path is rejected before a caller can reach the string-keyed
        // clear operation, leaving the other registered worktree filed.
        assert_eq!(
            db.worktree_record(&replacement_key)
                .unwrap()
                .unwrap()
                .folder_id,
            Some(folder_id)
        );
    }

    fn temp_repo(parent: &std::path::Path, name: &str) -> std::path::PathBuf {
        let repo = parent.join(name);
        std::fs::create_dir_all(&repo).unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "test@example.invalid"],
            &["config", "user.name", "test"],
            &["config", "commit.gpgsign", "false"],
            &["commit", "--allow-empty", "-q", "-m", "init"],
        ] {
            assert!(thegn_core::util::git_ok(&repo, args));
        }
        repo
    }

    #[test]
    fn folder_names_are_trimmed_and_empty_names_refuse() {
        assert_eq!(validate_folder_name("  Agents  ").unwrap(), "Agents");
        assert!(validate_folder_name(" \t ").is_err());
        let db = db();
        assert!(file_registered_worktree(&db, "/repo", "/repo/wt", "  ").is_err());
        assert!(db.folders_for_workspace("/repo").unwrap().is_empty());
    }

    #[test]
    fn folder_cli_accepts_file_and_clear_forms() {
        let cli = parse(&["thegn", "wt", "folder", "/repo/wt", "Pipeline"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(crate::Command::Wt {
                action: super::Action::Folder {
                    worktree,
                    name: Some(name),
                    clear: false,
                }
            }) if worktree == "/repo/wt" && name == "Pipeline"
        ));

        let cli = parse(&["thegn", "wt", "folder", "/repo/wt", "--clear"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(crate::Command::Wt {
                action: super::Action::Folder {
                    worktree,
                    name: None,
                    clear: true,
                }
            }) if worktree == "/repo/wt"
        ));
    }

    #[test]
    fn wt_new_folder_option_parses_for_single_and_program_creation() {
        for args in [
            &["thegn", "wt", "new", "feature", "--folder", "Pipeline"][..],
            &[
                "thegn",
                "wt",
                "new",
                "feature",
                "--program",
                "batch",
                "--folder",
                "Pipeline",
            ][..],
        ] {
            let cli = parse(args).unwrap();
            assert!(matches!(
                cli.command,
                Some(crate::Command::Wt {
                    action: super::Action::New {
                        folder: Some(ref name),
                        ..
                    }
                }) if name == "Pipeline"
            ));
        }
    }

    #[test]
    fn exact_branch_keeps_name_verbatim() {
        assert_eq!(
            exact_branch_name(Some("tg/b101-slug"), |_| false).unwrap(),
            "tg/b101-slug"
        );
    }

    #[test]
    fn exact_branch_refuses_missing_invalid_or_existing() {
        assert!(exact_branch_name(None, |_| false).is_err());
        assert!(exact_branch_name(Some("  "), |_| false).is_err());
        assert!(exact_branch_name(Some("bad..name"), |_| false).is_err());
        assert!(exact_branch_name(Some("-x"), |_| false).is_err());
        let e = exact_branch_name(Some("tg/x"), |b| b == "tg/x").unwrap_err();
        assert!(e.to_string().contains("conflicts with an existing branch"));
    }

    #[test]
    fn wt_new_rejects_unsafe_environment_name_before_repository_lookup() {
        let error = new_core(
            &Config::default(),
            NewOptions {
                name: Some("feature".into()),
                repo: None,
                base: None,
                env: Some("../outside".into()),
                profile: None,
                from_issue: None,
                account: None,
                exact_branch: false,
                folder: None,
            },
            std::path::Path::new("/"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("execution env name"));
    }

    #[test]
    fn wt_new_rejects_raw_names_and_base_options_before_repository_lookup() {
        for options in [
            NewOptions {
                name: Some("../topic".into()),
                repo: Some("/".into()),
                base: None,
                env: None,
                profile: None,
                from_issue: None,
                account: None,
                exact_branch: false,
                folder: None,
            },
            NewOptions {
                name: Some("topic".into()),
                repo: Some("/".into()),
                base: Some("--upload-pack=evil".into()),
                env: None,
                profile: None,
                from_issue: None,
                account: None,
                exact_branch: false,
                folder: None,
            },
        ] {
            let error =
                new_core(&Config::default(), options, std::path::Path::new(".")).unwrap_err();
            assert!(
                error.to_string().contains("worktree name")
                    || error.to_string().contains("revision"),
                "unexpected error: {error}"
            );
        }
    }

    #[test]
    fn wt_new_blank_from_issue_still_validates_the_raw_name() {
        // A blank `--from-issue` is ignored (the positional name is used), so
        // it must not switch off the path-identity check for that name.
        for blank in ["", "   "] {
            let error = new_core(
                &Config::default(),
                NewOptions {
                    name: Some("../topic".into()),
                    repo: Some("/".into()),
                    base: None,
                    env: None,
                    profile: None,
                    from_issue: Some(blank.into()),
                    account: None,
                    exact_branch: false,
                    folder: None,
                },
                std::path::Path::new("."),
            )
            .unwrap_err();
            assert!(
                error.to_string().contains("worktree name"),
                "blank --from-issue {blank:?} skipped name validation: {error}"
            );
        }
    }

    #[test]
    fn retry_during_failed_profile_pin_rollback_keeps_its_row_and_pin() {
        let state = crate::testenv::IsolatedState::new();
        let scratch = state.root().join("wt-profile-rollback");
        std::fs::create_dir_all(&scratch).unwrap();
        let repo = temp_repo(&scratch, "repo");
        let db = Db::open().unwrap();
        db.put_workspace(&repo.to_string_lossy(), "repo", "repo")
            .unwrap();
        let hook_started = scratch.join("post-destroy-started");
        let retry_done = scratch.join("retry-registered");
        let cfg = Config {
            worktrees_dir: scratch.join("checkouts").to_string_lossy().into_owned(),
            hooks: thegn_core::hooks::HooksConfig {
                post_destroy: vec![thegn_core::hooks::HookEntry::Command(format!(
                    "touch {} && i=0; while [ ! -e {} ] && [ $i -lt 1000 ]; \
                     do i=$((i + 1)); sleep 0.01; done; [ -e {} ]",
                    thegn_core::util::sh_quote(&hook_started.to_string_lossy()),
                    thegn_core::util::sh_quote(&retry_done.to_string_lossy()),
                    thegn_core::util::sh_quote(&retry_done.to_string_lossy()),
                ))],
                ..Default::default()
            },
            ..Config::default()
        };
        let path = thegn_core::worktree::allocate_worktree_path(&repo, "tg/profile-rollback", &cfg)
            .unwrap();
        let retry_repo = repo.clone();
        let retry_path = path.clone();
        let retry_hook_started = hook_started.clone();
        let retry_done_for_thread = retry_done.clone();
        let retry = std::thread::spawn(move || -> anyhow::Result<()> {
            let result = (|| {
                for _ in 0..1000 {
                    if retry_hook_started.exists() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                if !retry_hook_started.exists() {
                    anyhow::bail!("rollback hook did not start");
                }
                let retry_cfg = Config {
                    worktrees_dir: scratch.join("checkouts").to_string_lossy().into_owned(),
                    ..Config::default()
                };
                thegn_core::worktree::add_checked_with_state(
                    &retry_repo,
                    "tg/profile-rollback",
                    "main",
                    &retry_path,
                    &retry_cfg,
                )?;
                let retry_db = Db::open()?;
                let root_s = retry_repo.to_string_lossy().into_owned();
                let path_s = retry_path.to_string_lossy().into_owned();
                let tab = thegn_core::repo::branch_tab("repo", "tg/profile-rollback");
                retry_db.transaction(|db| {
                    db.put_worktree(&tab, &root_s, &path_s, "tg/profile-rollback", None, None)?;
                    db.set_worktree_sandbox_profile(
                        &path_s,
                        Some(thegn_core::config::SandboxProfile::Sealed),
                    )?;
                    Ok(())
                })?;
                Ok(())
            })();
            match (result, std::fs::write(&retry_done_for_thread, "done")) {
                (Err(error), _) => Err(error),
                (Ok(()), Err(error)) => Err(error.into()),
                (Ok(()), Ok(())) => Ok(()),
            }
        });

        // The store refuses to pin sealed-tunnel. During the resulting
        // PostDestroy hook, a retry recreates and registers the same path.
        let error = create_and_register(
            &cfg,
            &repo,
            "tg/profile-rollback",
            "main",
            WorktreeCreateOptions {
                env: None,
                profile: Some(thegn_core::config::SandboxProfile::SealedTunnel),
                folder: None,
            },
            &db,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("only standard and sealed can be pinned"),
            "expected injected sandbox profile pin failure: {error}"
        );
        retry.join().unwrap().unwrap();
        let path_s = path.to_string_lossy().into_owned();
        let row = db
            .worktrees()
            .unwrap()
            .into_iter()
            .find(|row| row.worktree == path_s)
            .expect("retry registration was removed during the first create's rollback");
        assert_eq!(row.sandbox_profile.as_deref(), Some("sealed"));
        assert!(path.is_dir(), "retry checkout was removed during rollback");
        assert!(thegn_core::worktree::branch_exists(
            &repo,
            "tg/profile-rollback"
        ));
    }

    fn blocking_post_create(command: &str) -> thegn_core::hooks::HookEntry {
        thegn_core::hooks::HookEntry::Spec(thegn_core::hooks::HookEntrySpec {
            command: command.into(),
            wait: Some(true),
            timeout_secs: Some(10),
            on_failure: Some(thegn_core::hooks::HookFailure::Block),
        })
    }

    /// Create `branch` in a fresh repo with `--env box` under `hooks`, expecting
    /// a failure. `prepare` runs against the state database file first.
    fn failed_env_create(
        state: &crate::testenv::IsolatedState,
        branch: &str,
        hooks: impl FnOnce(&std::path::Path, &std::path::Path) -> thegn_core::hooks::HooksConfig,
        prepare: impl FnOnce(&rusqlite::Connection),
    ) -> (Db, std::path::PathBuf, std::path::PathBuf, String) {
        let repo = temp_repo(state.root(), "repo");
        let db = Db::open().unwrap();
        db.put_workspace(&repo.to_string_lossy(), "repo", "repo")
            .unwrap();
        prepare(&rusqlite::Connection::open(thegn_core::db::state_db_path()).unwrap());
        let mut cfg = Config {
            worktrees_dir: state
                .root()
                .join("checkouts")
                .to_string_lossy()
                .into_owned(),
            ..Config::default()
        };
        let path = thegn_core::worktree::allocate_worktree_path(&repo, branch, &cfg).unwrap();
        cfg.hooks = hooks(&repo, &path);
        let error = create_and_register(
            &cfg,
            &repo,
            branch,
            "main",
            WorktreeCreateOptions {
                env: Some("box"),
                profile: None,
                folder: None,
            },
            &db,
        )
        .unwrap_err()
        .to_string();
        (db, repo, path, error)
    }

    #[test]
    fn failed_env_pin_rolls_back_creation_instead_of_using_the_ambient_env() {
        let state = crate::testenv::IsolatedState::new();
        let (db, repo, path, error) = failed_env_create(
            &state,
            "tg/env-pin",
            |_, _| Default::default(),
            |raw| {
                raw.execute_batch(
                    "CREATE TRIGGER fail_env BEFORE UPDATE OF env_name ON worktrees \
                     BEGIN SELECT RAISE(ABORT, 'injected'); END;",
                )
                .unwrap();
            },
        );

        assert!(error.contains("injected"), "{error}");
        assert!(db.worktrees().unwrap().is_empty());
        assert!(!path.exists());
        assert!(!thegn_core::worktree::branch_exists(&repo, "tg/env-pin"));
    }

    #[test]
    fn failed_post_create_rollback_keeps_the_row_of_the_surviving_checkout() {
        let state = crate::testenv::IsolatedState::new();
        // A locked worktree refuses removal, so the rollback cannot finish.
        let (db, _repo, path, error) = failed_env_create(
            &state,
            "tg/post-create",
            |repo, path| thegn_core::hooks::HooksConfig {
                post_create: vec![blocking_post_create(&format!(
                    "git -C {} worktree lock {}; exit 9",
                    thegn_core::util::sh_quote(&repo.to_string_lossy()),
                    thegn_core::util::sh_quote(&path.to_string_lossy()),
                ))],
                ..Default::default()
            },
            |_| {},
        );

        assert!(error.contains("rollback failed"), "{error}");
        assert!(path.is_dir());
        let row = db
            .worktree_record(&path.to_string_lossy())
            .unwrap()
            .expect("the surviving checkout must stay registered");
        assert_eq!(row.env_name.as_deref(), Some("box"));
    }

    #[test]
    fn post_create_rollback_keeps_the_row_of_a_retry_that_took_the_path() {
        let state = crate::testenv::IsolatedState::new();
        let (db, _repo, path, error) = failed_env_create(
            &state,
            "tg/post-create",
            |repo, path| thegn_core::hooks::HooksConfig {
                post_create: vec![blocking_post_create("exit 9")],
                // Stands in for a concurrent `wt new` taking the freed path.
                post_destroy: vec![thegn_core::hooks::HookEntry::Command(format!(
                    "git -C {} worktree add -q -b tg/post-create {} main",
                    thegn_core::util::sh_quote(&repo.to_string_lossy()),
                    thegn_core::util::sh_quote(&path.to_string_lossy()),
                ))],
                ..Default::default()
            },
            |_| {},
        );

        assert!(!error.contains("rollback failed"), "{error}");
        assert!(path.join(".git").exists(), "hook recreated the checkout");
        assert!(
            db.worktree_record(&path.to_string_lossy())
                .unwrap()
                .is_some(),
            "the retry lost its registration"
        );
    }

    #[test]
    fn post_create_rollback_drops_the_row_with_the_checkout() {
        let state = crate::testenv::IsolatedState::new();
        let (db, _repo, path, _error) = failed_env_create(
            &state,
            "tg/post-create",
            |_, _| thegn_core::hooks::HooksConfig {
                post_create: vec![blocking_post_create("exit 9")],
                ..Default::default()
            },
            |_| {},
        );

        assert!(!path.exists());
        assert!(db.worktrees().unwrap().is_empty());
    }

    #[test]
    fn program_new_rejects_raw_feature_before_database_lookup() {
        let error = super::new_batched(
            &Config::default(),
            Some("../topic".into()),
            "missing",
            None,
            None,
            Some("../build".into()),
            None,
            None,
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("worktree name"));
        let error = super::new_batched(
            &Config::default(),
            Some("topic".into()),
            "missing",
            None,
            Some("--upload-pack=evil".into()),
            None,
            None,
            None,
            false,
        )
        .unwrap_err();
        assert!(error.to_string().contains("revision"));
    }

    #[test]
    fn exact_branch_flag_constraints() {
        assert!(parse(&["thegn", "wt", "new", "tg/x", "--exact-branch"]).is_ok());
        assert!(parse(&["thegn", "wt", "new", "--exact-branch"]).is_err());
        assert!(parse(&["thegn", "wt", "new", "--batch", "lanes.txt"]).is_ok());
        assert!(
            parse(&[
                "thegn",
                "wt",
                "new",
                "--batch",
                "lanes.txt",
                "--exact-branch"
            ])
            .is_ok()
        );
        assert!(parse(&["thegn", "wt", "new", "name", "--batch", "lanes.txt"]).is_err());
        assert!(
            parse(&[
                "thegn",
                "wt",
                "new",
                "x",
                "--exact-branch",
                "--program",
                "p"
            ])
            .is_err()
        );
        assert!(
            parse(&[
                "thegn",
                "wt",
                "new",
                "x",
                "--exact-branch",
                "--from-issue",
                "a:b"
            ])
            .is_err()
        );
    }

    #[test]
    fn creation_folder_prefers_explicit_then_uses_configured_default() {
        assert_eq!(effective_folder(None, None), None);
        assert_eq!(
            effective_folder(None, Some("Agents")),
            Some(("Agents", FolderSource::Configured))
        );
        assert_eq!(
            effective_folder(Some("Review"), Some("Agents")),
            Some(("Review", FolderSource::Explicit))
        );
    }

    #[test]
    fn registered_folder_filing_retries_busy_without_overwriting_a_move() {
        let db = db();
        db.put_workspace("/repo", "repo", "repo").unwrap();
        db.put_worktree("repo/lane", "/repo", "/repo/lane", "tg/lane", None, None)
            .unwrap();
        let manual = db.ensure_folder("/repo", "Manual", "repo", "repo").unwrap();
        let mut attempts = 0;

        let result = retry_creation_folder_filing(|| {
            attempts += 1;
            if attempts == 1 {
                db.set_worktree_folder("/repo/lane", Some(manual))?;
                return Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                    Some("database is locked".into()),
                )
                .into());
            }
            file_registered_worktree(&db, "/repo", "/repo/lane", "Pipelines")
        });

        assert!(result.is_err(), "a concurrent manual move wins over retry");
        assert_eq!(attempts, 2);
        assert_eq!(
            db.worktree_record("/repo/lane").unwrap().unwrap().folder_id,
            Some(manual)
        );
    }

    #[test]
    fn registered_folder_filing_recovers_busy_for_the_same_worktree() {
        let db = db();
        db.put_workspace("/repo", "repo", "repo").unwrap();
        db.put_worktree("repo/lane", "/repo", "/repo/lane", "tg/lane", None, None)
            .unwrap();
        db.set_worktree_env("/repo/lane", "pipeline").unwrap();
        let mut attempts = 0;

        retry_creation_folder_filing(|| {
            attempts += 1;
            if attempts == 1 {
                return Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                    Some("database is locked".into()),
                )
                .into());
            }
            file_registered_worktree(&db, "/repo", "/repo/lane", "Pipelines")
        })
        .unwrap();

        assert_eq!(attempts, 2);
        let row = db.worktree_record("/repo/lane").unwrap().unwrap();
        assert_eq!(row.repo_root, "/repo");
        assert_eq!(row.env_name.as_deref(), Some("pipeline"));
        let folders = db.folders_for_workspace("/repo").unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(row.folder_id, Some(folders[0].folder_id));
    }

    #[test]
    fn concurrent_pipeline_creates_file_each_registered_worktree_once() {
        let scratch = std::env::temp_dir().join(format!("tg-wt-parallel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).unwrap();
        let repo = temp_repo(&scratch, "repo");
        let db_path = scratch.join("state.sqlite");
        let setup_db = thegn_core::db::Db::open_at(&db_path).unwrap();
        setup_db
            .put_workspace(&repo.to_string_lossy(), "repo", "repo")
            .unwrap();
        drop(setup_db);
        let cfg = Config {
            worktrees_dir: scratch.join("checkouts").to_string_lossy().into_owned(),
            ..Config::default()
        };
        let start = std::sync::Arc::new(std::sync::Barrier::new(8));
        let mut workers = Vec::new();
        for lane in 0..8 {
            let repo = repo.clone();
            let db_path = db_path.clone();
            let cfg = cfg.clone();
            let start = start.clone();
            workers.push(std::thread::spawn(move || {
                let db = thegn_core::db::Db::open_at(&db_path).unwrap();
                start.wait();
                create_and_register(
                    &cfg,
                    &repo,
                    &format!("tg/pipeline-{lane}"),
                    "main",
                    WorktreeCreateOptions {
                        env: Some("pipeline"),
                        profile: None,
                        folder: Some("Pipelines"),
                    },
                    &db,
                )
                .unwrap()
            }));
        }
        let created: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
        let db = thegn_core::db::Db::open_at(&db_path).unwrap();
        let folders = db.folders_for_workspace(&repo.to_string_lossy()).unwrap();
        assert_eq!(folders.len(), 1);
        let filed_paths: Vec<_> = created
            .iter()
            .map(|(path, filing_error)| {
                assert!(filing_error.is_none(), "{filing_error:?}");
                let row = db.worktree_record(path).unwrap().unwrap();
                assert_eq!(row.folder_id, Some(folders[0].folder_id));
                assert_eq!(row.env_name.as_deref(), Some("pipeline"));
                path
            })
            .collect();
        assert_eq!(filed_paths.len(), 8);
        assert_eq!(
            filed_paths
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            8
        );
        let _ = std::fs::remove_dir_all(scratch);
    }

    #[test]
    fn create_and_register_applies_default_override_reuse_and_repo_scope() {
        let scratch =
            std::env::temp_dir().join(format!("tg-wt-default-folder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch); // best-effort: test tmp cleanup
        std::fs::create_dir_all(&scratch).unwrap();
        let first_repo = temp_repo(&scratch, "first");
        let second_repo = temp_repo(&scratch, "second");
        let db = db();
        db.put_workspace(&first_repo.to_string_lossy(), "first", "repo")
            .unwrap();
        db.put_workspace(&second_repo.to_string_lossy(), "second", "repo")
            .unwrap();
        let cfg = Config {
            default_folder: Some("Agents".into()),
            worktrees_dir: scratch.join("checkouts").to_string_lossy().into_owned(),
            ..Config::default()
        };

        let create = |root: &std::path::Path, branch: &str, folder: Option<&str>| {
            create_and_register(
                &cfg,
                root,
                branch,
                "main",
                WorktreeCreateOptions {
                    env: None,
                    profile: None,
                    folder,
                },
                &db,
            )
            .unwrap()
        };
        let (first_path, filing_error) = create(&first_repo, "tg/default-one", None);
        assert!(filing_error.is_none());
        let first_record = db.worktree_record(&first_path).unwrap().unwrap();
        let first_folder_id = first_record.folder_id.expect("configured default applied");

        let (repeat_path, filing_error) = create(&first_repo, "tg/default-two", None);
        assert!(filing_error.is_none());
        let repeat_record = db.worktree_record(&repeat_path).unwrap().unwrap();
        assert_eq!(repeat_record.folder_id, Some(first_folder_id));
        assert_eq!(
            db.folders_for_workspace(&first_repo.to_string_lossy())
                .unwrap()
                .len(),
            1
        );

        let (override_path, filing_error) = create(&first_repo, "tg/explicit", Some("Review"));
        assert!(filing_error.is_none());
        let override_record = db.worktree_record(&override_path).unwrap().unwrap();
        let override_folder_id = override_record.folder_id.expect("explicit folder applied");
        assert_ne!(override_folder_id, first_folder_id);

        let (second_path, filing_error) = create(&second_repo, "tg/default", None);
        assert!(filing_error.is_none());
        let second_record = db.worktree_record(&second_path).unwrap().unwrap();
        let second_folder_id = second_record
            .folder_id
            .expect("second repo default applied");
        assert_ne!(second_folder_id, first_folder_id);
        assert_eq!(
            db.folders_for_workspace(&second_repo.to_string_lossy())
                .unwrap()
                .len(),
            1
        );

        let no_default_cfg = Config {
            default_folder: None,
            ..cfg.clone()
        };
        let (unfiled_path, filing_error) = create_and_register(
            &no_default_cfg,
            &first_repo,
            "tg/unfiled",
            "main",
            WorktreeCreateOptions {
                env: None,
                profile: None,
                folder: None,
            },
            &db,
        )
        .unwrap();
        assert!(filing_error.is_none());
        assert_eq!(
            db.worktree_record(&unfiled_path)
                .unwrap()
                .unwrap()
                .folder_id,
            None
        );

        let _ = std::fs::remove_dir_all(scratch); // best-effort: test tmp cleanup
    }

    #[test]
    fn wt_create_records_created_at() {
        let scratch = std::env::temp_dir().join(format!("tg-wt-created-at-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch); // best-effort: test tmp cleanup
        std::fs::create_dir_all(&scratch).unwrap();
        let repo = temp_repo(&scratch, "repo");
        let db = db();
        db.put_workspace(&repo.to_string_lossy(), "repo", "repo")
            .unwrap();
        let cfg = Config {
            worktrees_dir: scratch.join("checkouts").to_string_lossy().into_owned(),
            ..Config::default()
        };

        let create_started_at = thegn_core::util::now();
        let (path, filing_error) = create_and_register(
            &cfg,
            &repo,
            "tg/created-at",
            "main",
            WorktreeCreateOptions {
                env: None,
                profile: None,
                folder: None,
            },
            &db,
        )
        .unwrap();
        let checked_at = thegn_core::util::now();
        assert!(filing_error.is_none(), "{filing_error:?}");
        let record = db.worktree_record(&path).unwrap().unwrap();
        assert!(record.created_at > 0, "created_at should be recorded");
        assert!(
            record.created_at >= create_started_at && record.created_at <= checked_at,
            "created_at should fall within create: {} (started {create_started_at}, checked {checked_at})",
            record.created_at,
        );

        let _ = std::fs::remove_dir_all(scratch); // best-effort: test tmp cleanup
    }

    #[test]
    fn configured_default_never_fails_creation_but_explicit_folder_does() {
        let scratch =
            std::env::temp_dir().join(format!("tg-wt-default-tomb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch); // best-effort: test tmp cleanup
        std::fs::create_dir_all(&scratch).unwrap();
        let repo = temp_repo(&scratch, "gone");
        let db = db();
        db.put_workspace(&repo.to_string_lossy(), "gone", "repo")
            .unwrap();
        db.tombstone_workspace(&repo.to_string_lossy()).unwrap();
        let cfg = Config {
            default_folder: Some("Agents".into()),
            worktrees_dir: scratch.join("checkouts").to_string_lossy().into_owned(),
            ..Config::default()
        };

        // Configured default + tombstoned workspace: created, unfiled, success
        // (also the `--program` member path, which reads the same tuple).
        let (path, filing_error) = create_and_register(
            &cfg,
            &repo,
            "tg/cfg-default",
            "main",
            WorktreeCreateOptions {
                env: None,
                profile: None,
                folder: None,
            },
            &db,
        )
        .unwrap();
        assert!(filing_error.is_none(), "{filing_error:?}");
        assert!(std::path::Path::new(&path).exists());
        assert_eq!(db.worktree_record(&path).unwrap().unwrap().folder_id, None);

        // Explicit --folder + tombstoned workspace: still refused up front.
        let err = create_and_register(
            &cfg,
            &repo,
            "tg/explicit-refused",
            "main",
            WorktreeCreateOptions {
                env: None,
                profile: None,
                folder: Some("Review"),
            },
            &db,
        )
        .unwrap_err();
        assert!(err.to_string().contains("was removed from thegn"), "{err}");

        let _ = std::fs::remove_dir_all(scratch); // best-effort: test tmp cleanup
    }

    #[test]
    fn repeated_filing_is_case_insensitive_and_trimmed() {
        let db = db();
        register_and_file_worktree(&db, "/repo", "/repo/wt", "feature", "  Agents ").unwrap();
        register_and_file_worktree(&db, "/repo", "/repo/wt", "feature", " agents  ").unwrap();

        let folders = db.folders_for_workspace("/repo").unwrap();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].name, "Agents");
        assert_eq!(
            db.worktree_record("/repo/wt").unwrap().unwrap().folder_id,
            Some(folders[0].folder_id)
        );
    }

    #[test]
    fn absent_worktree_row_is_registered_before_filing() {
        let db = db();
        assert!(db.worktree_record("/repo/new").unwrap().is_none());

        register_and_file_worktree(&db, "/repo", "/repo/new", "new", "Pipeline").unwrap();

        let row = db.worktree_record("/repo/new").unwrap().unwrap();
        assert_eq!(row.repo_root, "/repo");
        assert!(row.folder_id.is_some());
    }

    /// The real production halves, in the order the CLI and daemon run them.
    fn assign(db: &Db, target: &str, name: &str) -> anyhow::Result<String> {
        let resolved = super::resolve_folder_target(std::path::Path::new(target))?;
        super::file_folder_target(db, &resolved, name)
    }

    #[test]
    fn batched_preflight_refuses_a_bad_new_name_but_accepts_an_existing_one() {
        use super::preflight_new_folder_name as pre;
        let db = db();
        db.put_workspace("/a", "a", "dir").unwrap();
        db.put_workspace("/b", "b", "dir").unwrap();
        let long = "L".repeat(80);
        // New 65-char name: refused before anything is created.
        assert!(pre(&db, ["/a", "/b"], &"N".repeat(65)).is_err());
        // Existing in every target repo: accepted as-is.
        db.ensure_folder("/a", &long, "a", "dir").unwrap();
        db.ensure_folder("/b", &long, "b", "dir").unwrap();
        assert!(pre(&db, ["/a", "/b"], &long).is_ok());
        // Existing in only one repo: the other would CREATE it, so refused.
        db.put_workspace("/c", "c", "dir").unwrap();
        assert!(pre(&db, ["/a", "/c"], &long).is_err());
    }

    #[test]
    fn control_assignment_registers_an_absent_row_for_a_real_git_worktree() {
        let repo = tempfile::tempdir().unwrap();
        assert!(thegn_core::util::git_ok(
            repo.path(),
            &["init", "--initial-branch=main"]
        ));
        let db = db();
        // Canonical: macOS tempdirs live under the `/private/var` alias.
        let path = repo
            .path()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(db.worktree_record(&path).unwrap().is_none());

        assign(&db, &path, "  Agents ").unwrap();

        let row = db.worktree_record(&path).unwrap().unwrap();
        assert_eq!(row.repo_root, path);
        assert!(row.folder_id.is_some());
        assert_eq!(db.folders_for_workspace(&path).unwrap()[0].name, "Agents");
    }

    #[test]
    fn rejected_assignment_does_not_register_the_worktree() {
        let repo = tempfile::tempdir().unwrap();
        assert!(thegn_core::util::git_ok(
            repo.path(),
            &["init", "--initial-branch=main"]
        ));
        let db = db();
        let path = repo.path().canonicalize().unwrap();
        let error = assign(&db, &path.to_string_lossy(), "   ").unwrap_err();
        assert!(matches!(
            error.downcast_ref::<super::FolderAssignError>(),
            Some(super::FolderAssignError::InvalidName(_))
        ));
        assert!(db.worktrees().unwrap().is_empty());
    }

    #[test]
    fn folder_names_reject_control_characters_and_overlong_names() {
        use super::validate_new_folder_name as new_name;
        assert!(new_name("a\tb").is_err());
        assert!(new_name("a\u{7}").is_err());
        let max = "é".repeat(super::MAX_FOLDER_NAME_CHARS);
        assert_eq!(new_name(&max).unwrap(), max);
        assert!(new_name(&format!("{max}x")).is_err());
        assert!(validate_folder_name("   ").is_err());
    }

    #[test]
    fn existing_overlong_folder_stays_assignable_but_a_new_one_is_rejected() {
        let db = db();
        let long = "L".repeat(80);
        // Created elsewhere (TUI has no cap).
        db.put_workspace("/repo", "repo", "dir").unwrap();
        db.ensure_folder("/repo", &long, "repo", "dir").unwrap();
        assert_eq!(
            check_folder_fileable(&db, "/repo", &format!(" {} ", long.to_lowercase())).unwrap(),
            long.to_lowercase()
        );
        assert!(check_folder_fileable(&db, "/repo", &"M".repeat(80)).is_err());
        assert!(check_folder_fileable(&db, "/repo", "  ").is_err());
    }

    #[test]
    fn repo_mismatch_writes_nothing() {
        let db = db();
        db.put_worktree("o/main", "/other", "/repo/wt", "main", None, None)
            .unwrap();
        let err =
            register_and_file_worktree(&db, "/repo", "/repo/wt", "main", "Agents").unwrap_err();
        assert!(matches!(
            err.downcast_ref::<super::FolderAssignError>(),
            Some(super::FolderAssignError::RepoMismatch(_))
        ));
        assert!(db.folders_for_workspace("/repo").unwrap().is_empty());
        assert!(
            !db.workspaces()
                .unwrap()
                .iter()
                .any(|w| w.repo_path == "/repo")
        );
    }

    #[test]
    fn control_assignment_rejects_a_plain_directory() {
        let dir = tempfile::tempdir().unwrap();
        let db = db();
        let error = assign(&db, &dir.path().to_string_lossy(), "Agents")
            .unwrap_err()
            .to_string();
        assert!(error.contains("not a git worktree"), "{error}");
        assert!(db.worktrees().unwrap().is_empty());
    }

    #[test]
    fn folders_are_repo_scoped_and_foreign_identity_is_rejected() {
        let db = db();
        register_and_file_worktree(&db, "/repo/a", "/repo/a/wt", "same", "Pipeline").unwrap();
        register_and_file_worktree(&db, "/repo/b", "/repo/b/wt", "same", "Pipeline").unwrap();

        let a = db.folders_for_workspace("/repo/a").unwrap();
        let b = db.folders_for_workspace("/repo/b").unwrap();
        assert_eq!(a.len(), 1);
        assert_eq!(b.len(), 1);
        assert_ne!(a[0].folder_id, b[0].folder_id);
        assert!(
            !db.set_worktree_folder_if_identity(
                "/repo/a/wt",
                "/repo/a",
                b[0].folder_id,
                &b[0].name
            )
            .unwrap()
        );
        assert_eq!(
            db.worktree_record("/repo/a/wt").unwrap().unwrap().folder_id,
            Some(a[0].folder_id)
        );
    }

    #[test]
    fn renamed_folder_identity_race_is_rejected() {
        let db = db();
        register_and_file_worktree(&db, "/repo", "/repo/wt", "feature", "Pipeline").unwrap();
        let folder = db.folders_for_workspace("/repo").unwrap().remove(0);
        db.set_worktree_folder("/repo/wt", None).unwrap();
        db.rename_folder(folder.folder_id, "Renamed").unwrap();

        assert!(
            !db.set_worktree_folder_if_identity(
                "/repo/wt",
                "/repo",
                folder.folder_id,
                &folder.name,
            )
            .unwrap(),
            "a rename between lookup and the identity-checked write must fail"
        );
        assert_eq!(
            db.worktree_record("/repo/wt").unwrap().unwrap().folder_id,
            None,
            "a stale identity must not file the worktree"
        );
    }

    #[test]
    fn deleted_folder_identity_race_is_rejected() {
        let db = db();
        register_and_file_worktree(&db, "/repo", "/repo/wt", "feature", "Pipeline").unwrap();
        let folder = db.folders_for_workspace("/repo").unwrap().remove(0);
        db.set_worktree_folder("/repo/wt", None).unwrap();
        db.del_folder(folder.folder_id).unwrap();

        assert!(
            !db.set_worktree_folder_if_identity(
                "/repo/wt",
                "/repo",
                folder.folder_id,
                &folder.name,
            )
            .unwrap()
        );
        assert_eq!(
            db.worktree_record("/repo/wt").unwrap().unwrap().folder_id,
            None
        );
    }

    #[test]
    fn clearing_unfiles_without_deleting_the_folder() {
        let db = db();
        register_and_file_worktree(&db, "/repo", "/repo/wt", "feature", "Pipeline").unwrap();
        let folder = db.folders_for_workspace("/repo").unwrap().remove(0);
        assert!(clear_folder_if_registered(&db, "/repo/wt").unwrap());

        assert_eq!(
            db.worktree_record("/repo/wt").unwrap().unwrap().folder_id,
            None
        );
        assert_eq!(db.folders_for_workspace("/repo").unwrap(), vec![folder]);
    }

    #[test]
    fn filing_an_existing_row_leaves_its_identity_untouched() {
        let db = db();
        db.put_workspace("/repo", "repo", "repo").unwrap();
        db.put_worktree("repo/orig", "/repo", "/repo/wt", "orig", None, None)
            .unwrap();
        // The live branch has drifted; a stale sibling holds the drifted tab.
        register_and_file_worktree(&db, "/repo", "/repo/wt", "drifted", "Agents").unwrap();
        let row = db.worktree_record("/repo/wt").unwrap().unwrap();
        assert_eq!(row.branch, "orig");
        assert_eq!(row.tab_name, "repo/orig");
        assert!(row.folder_id.is_some());
    }

    #[test]
    fn clearing_an_unregistered_path_creates_no_row() {
        let db = db();
        assert!(!clear_folder_if_registered(&db, "/repo/ghost").unwrap());
        assert!(db.worktree_record("/repo/ghost").unwrap().is_none());

        register_and_file_worktree(&db, "/repo", "/repo/wt", "feature", "Pipeline").unwrap();
        assert!(clear_folder_if_registered(&db, "/repo/wt").unwrap());
        assert_eq!(
            db.worktree_record("/repo/wt").unwrap().unwrap().folder_id,
            None
        );
    }

    #[test]
    fn precheck_refuses_a_tombstoned_workspace_and_bad_names_before_creation() {
        let db = db();
        assert_eq!(
            check_folder_fileable(&db, "/repo", "  Agents ").unwrap(),
            "Agents"
        );
        assert!(check_folder_fileable(&db, "/repo", "  ").is_err());

        db.tombstone_workspace("/gone").unwrap();
        assert!(db.workspace_tombstoned("/gone").unwrap());
        let err = check_folder_fileable(&db, "/gone", "Agents").unwrap_err();
        assert!(err.to_string().contains("was removed from thegn"));
        // Refusing must not have written anything.
        assert!(db.folders_for_workspace("/gone").unwrap().is_empty());
    }

    #[test]
    fn configured_default_files_softly_for_control_creation() {
        let db = db();
        db.put_worktree("repo/feature", "/repo", "/repo/wt", "feature", None, None)
            .unwrap();
        assert!(super::file_configured_default(&db, None, "/repo", "/repo/wt").is_none());
        assert_eq!(
            db.worktree_record("/repo/wt").unwrap().unwrap().folder_id,
            None
        );
        assert!(super::file_configured_default(&db, Some("Agents"), "/repo", "/repo/wt").is_none());
        assert!(
            db.worktree_record("/repo/wt")
                .unwrap()
                .unwrap()
                .folder_id
                .is_some()
        );
        // Tombstoned workspace and an invalid name: warning, never an error, unfiled.
        db.put_worktree("gone/f", "/gone", "/gone/wt", "f", None, None)
            .unwrap();
        db.tombstone_workspace("/gone").unwrap();
        let w = super::file_configured_default(&db, Some("Agents"), "/gone", "/gone/wt").unwrap();
        assert!(w.contains("left unfiled"), "{w}");
        assert_eq!(
            db.worktree_record("/gone/wt").unwrap().unwrap().folder_id,
            None
        );
        assert!(super::file_configured_default(&db, Some("  "), "/repo", "/repo/wt").is_some());
    }

    #[test]
    fn configured_default_retries_transient_busy_for_the_registered_path() {
        let mut attempts = 0;
        let warning =
            super::file_configured_default_with(Some("Pipelines"), "/repo/lane", |name| {
                attempts += 1;
                assert_eq!(name, "Pipelines");
                if attempts == 1 {
                    return Err(rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                        Some("database is locked".into()),
                    )
                    .into());
                }
                Ok(())
            });

        assert_eq!(attempts, 2);
        assert_eq!(warning, None);
    }

    #[test]
    fn deleting_a_folder_unfiles_its_worktrees() {
        let db = db();
        register_and_file_worktree(&db, "/repo", "/repo/wt", "feature", "Pipeline").unwrap();
        let folder_id = db.folders_for_workspace("/repo").unwrap()[0].folder_id;
        db.del_folder(folder_id).unwrap();

        assert!(db.folders_for_workspace("/repo").unwrap().is_empty());
        assert_eq!(
            db.worktree_record("/repo/wt").unwrap().unwrap().folder_id,
            None
        );
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "the test drives Git synchronously; no event loop runs here"
    )]
    fn claim_stamps_legacy_rows_and_leaves_other_instances_alone() {
        use super::claim_registered;
        use thegn_core::worktree_owner::{self as owner, InstanceOwner, Ownership};
        let state = crate::testenv::IsolatedState::new();
        let base = state.root().canonicalize().unwrap();
        let repo = base.join("repo");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let output = thegn_core::util::git_cmd(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "t@example.invalid"]);
        git(&["config", "user.name", "t"]);
        git(&["commit", "--allow-empty", "-q", "-m", "init"]);
        // Plain Git worktrees: what a thegn without owner markers left behind.
        let db = Db::open_memory().unwrap();
        let mut paths = Vec::new();
        for name in ["legacy", "foreign", "gone"] {
            let path = base.join(name);
            let text = path.to_str().unwrap().to_owned();
            if name != "gone" {
                git(&["worktree", "add", "-q", "-b", name, &text]);
            }
            db.put_worktree(name, repo.to_str().unwrap(), &text, name, None, None)
                .unwrap();
            paths.push(path);
        }
        let ours = InstanceOwner::current();
        let other = InstanceOwner {
            label: "dev".into(),
            state_dir: "/elsewhere".into(),
        };
        owner::claim(&repo, &paths[1], &other, false).unwrap();

        let cfg = thegn_core::config::Config::default();
        let report = claim_registered(&cfg, &db, &ours).unwrap();
        assert_eq!((report.stamped, report.already_ours), (1, 0));
        assert_eq!(report.kept.len(), 2, "{report:?}");
        assert!(
            report
                .kept
                .iter()
                .any(|(_, why)| why.contains("owned by dev"))
        );
        assert_eq!(owner::ownership(&repo, &paths[0]), Ownership::Ours);
        assert_eq!(owner::ownership(&repo, &paths[1]), Ownership::Other(other));

        let again = claim_registered(&cfg, &db, &ours).unwrap();
        assert_eq!((again.stamped, again.already_ours), (0, 1));
    }

    #[test]
    fn claim_parses_with_and_without_paths() {
        assert!(parse(&["thegn", "wt", "claim"]).is_ok());
        assert!(parse(&["thegn", "wt", "claim", "/x", "/y"]).is_ok());
    }

    #[test]
    fn reopen_parses_the_path_argument() {
        assert!(parse(&["thegn", "wt", "reopen", "/x"]).is_ok());
    }
}

#[cfg(test)]
mod member_probe_tests {
    use super::{member_branch_states, plan_member_probes};

    fn temp_repo(parent: &std::path::Path, name: &str) -> std::path::PathBuf {
        let repo = parent.join(name);
        std::fs::create_dir_all(&repo).unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "test@example.invalid"],
            &["config", "user.name", "test"],
            &["config", "commit.gpgsign", "false"],
            &["commit", "--allow-empty", "-q", "-m", "init"],
        ] {
            assert!(thegn_core::util::git_ok(&repo, args));
        }
        repo
    }

    #[test]
    fn member_branch_states_report_an_unreadable_member_instead_of_absent() {
        let broken = tempfile::tempdir_in("/tmp").unwrap();
        let members = vec![(
            broken.path().to_string_lossy().into_owned(),
            "broken".to_string(),
        )];

        let probes = member_branch_states(&members, "feat/x", None);

        assert!(probes.states.is_empty());
        assert_eq!(probes.unreadable.len(), 1);
        assert_eq!(probes.unreadable[0].0, "broken");
        assert!(
            probes.unreadable[0]
                .1
                .contains("could not check branch feat/x")
        );
    }

    #[test]
    fn member_branch_states_classify_present_and_absent_branches() {
        let parent = tempfile::tempdir_in("/tmp").unwrap();
        let repo = temp_repo(parent.path(), "repo");
        let members = vec![(repo.to_string_lossy().into_owned(), "api".to_string())];

        let present = member_branch_states(&members, "main", None);
        assert_eq!(present.states.len(), 1);
        assert!(present.states[0].has_branch);
        assert!(present.unreadable.is_empty());

        let absent = member_branch_states(&members, "feat/none", None);
        assert_eq!(absent.states.len(), 1);
        assert!(!absent.states[0].has_branch);
        assert!(absent.unreadable.is_empty());
    }

    #[test]
    fn member_branch_states_split_a_mixed_program() {
        let parent = tempfile::tempdir_in("/tmp").unwrap();
        let repo = temp_repo(parent.path(), "repo");
        let broken = parent.path().join("broken");
        std::fs::create_dir(&broken).unwrap();
        let members = vec![
            (repo.to_string_lossy().into_owned(), "api".to_string()),
            (broken.to_string_lossy().into_owned(), "broken".to_string()),
        ];

        let probes = member_branch_states(&members, "feat/x", None);

        assert_eq!(probes.states.len(), 1);
        assert_eq!(probes.states[0].repo_name, "api");
        assert_eq!(probes.unreadable.len(), 1);
        assert_eq!(probes.unreadable[0].0, "broken");
    }

    #[test]
    fn member_branch_states_skip_members_outside_the_repos_filter() {
        let parent = tempfile::tempdir_in("/tmp").unwrap();
        let repo = temp_repo(parent.path(), "repo");
        let broken = parent.path().join("broken");
        std::fs::create_dir(&broken).unwrap();
        let members = vec![
            (repo.to_string_lossy().into_owned(), "api".to_string()),
            (broken.to_string_lossy().into_owned(), "broken".to_string()),
        ];
        let filter = vec!["api".to_string()];

        let probes = member_branch_states(&members, "feat/x", Some(&filter));

        assert_eq!(probes.states.len(), 1);
        assert_eq!(probes.states[0].repo_name, "api");
        assert!(
            probes.unreadable.is_empty(),
            "unselected member must not be probed: {:?}",
            probes.unreadable
        );
        let (plan, unreadable) = plan_member_probes("feat/x", &probes, Some(&filter));
        assert_eq!(plan.members.len(), 1);
        assert!(plan.unknown_repos.is_empty());
        assert!(unreadable.is_empty());
    }

    #[test]
    fn plan_member_probes_keeps_selected_unreadable_member_without_calling_it_unknown() {
        let parent = tempfile::tempdir_in("/tmp").unwrap();
        let broken = parent.path().join("broken");
        std::fs::create_dir(&broken).unwrap();
        let members = vec![(broken.to_string_lossy().into_owned(), "broken".to_string())];
        let probes = member_branch_states(&members, "feat/x", None);
        let filter = vec!["broken".to_string()];

        let (plan, unreadable) = plan_member_probes("feat/x", &probes, Some(&filter));

        assert!(plan.members.is_empty());
        assert!(plan.unknown_repos.is_empty());
        assert_eq!(unreadable.len(), 1);
        assert_eq!(unreadable[0].0, "broken");
    }

    #[test]
    fn plan_member_probes_excludes_unreadable_members_outside_filter() {
        let parent = tempfile::tempdir_in("/tmp").unwrap();
        let repo = temp_repo(parent.path(), "api");
        let broken = parent.path().join("broken");
        std::fs::create_dir(&broken).unwrap();
        let members = vec![
            (repo.to_string_lossy().into_owned(), "api".to_string()),
            (broken.to_string_lossy().into_owned(), "broken".to_string()),
        ];
        let probes = member_branch_states(&members, "feat/x", None);
        let filter = vec!["api".to_string()];

        let (plan, unreadable) = plan_member_probes("feat/x", &probes, Some(&filter));

        assert_eq!(plan.members.len(), 1);
        assert_eq!(plan.members[0].repo_name, "api");
        assert!(plan.unknown_repos.is_empty());
        assert!(unreadable.is_empty());
    }
}
