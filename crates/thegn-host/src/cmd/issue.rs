//! `thegn issue <action>` — GitHub Issue data + actions for a worktree.
//!
//! list / view / create / comment over `thegn_core::forge`.

use anyhow::{Context, Result};
use sha2::Digest as _;
use thegn_core::forge::{CreateIssueOpts, ForgeIssue as Issue};
use thegn_core::remote::GitLoc;
use thegn_core::{msg, outln};

use crate::cmd::resolve_worktree;

pub(crate) const HANDOFF_STATE_HOME_ENV: &str = "THEGN_HANDOFF_STATE_HOME";

#[derive(Debug)]
pub(crate) struct HandoffUnavailable;

impl std::fmt::Display for HandoffUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("issue handoff directory is unavailable")
    }
}

impl std::error::Error for HandoffUnavailable {}

/// Issue subcommands (mirrors the legacy `IssueAction`).
#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// List issues for the repository.
    ///
    /// Two modes. Default: the worktree's **forge** (`gh`) issues, filtered by
    /// `--state`. Passing `--status` (or `--limit`) switches to the configured
    /// **tracker** (`[issues]` — Linear/Jira/Kaneo/GitHub-tracker), the
    /// provider-agnostic model a supervisor batches over (THE-57).
    List {
        #[command(flatten)]
        target: super::target::WorktreeFlag,
        /// Forge mode: filter by state (open, closed, all).
        #[arg(long, default_value = "open")]
        state: String,
        /// Tracker mode: comma-separated statuses
        /// (backlog,todo,in_progress,done,cancelled). Selects the tracker path.
        #[arg(long)]
        status: Option<String>,
        /// Tracker mode: cap the number of issues returned.
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// View a specific issue.
    View {
        #[command(flatten)]
        target: super::target::WorktreeFlag,
        number: u64,
        #[arg(long)]
        json: bool,
    },
    /// Create a new issue.
    Create {
        #[command(flatten)]
        target: super::target::WorktreeFlag,
        title: String,
        #[arg(long)]
        body: Option<String>,
        /// Comma-separated labels.
        #[arg(long)]
        labels: Option<String>,
    },
    /// Add a comment to an issue.
    Comment {
        #[command(flatten)]
        target: super::target::WorktreeFlag,
        number: u64,
        body: String,
    },
    /// Act on a TRACKER issue (Linear/Jira/Kaneo/GitHub-tracker) by exact account.
    Tracker {
        #[command(subcommand)]
        action: super::issue_tracker::TrackerAction,
    },
    /// Print the writable per-worktree handoff directory for a Linear issue.
    Handoff { issue: String },
}

pub fn run(
    cfg: &thegn_core::config::Config,
    action: Action,
    config_path: &std::path::Path,
) -> Result<()> {
    match action {
        Action::List {
            target,
            state,
            status,
            limit,
            json,
        } => {
            // `--status`/`--limit` select the tracker path; otherwise the
            // historical forge (`gh`) listing.
            if status.is_some() || limit.is_some() {
                let scope_dir = tracker_scope_dir(target.worktree)?;
                list_tracker_issues(
                    cfg,
                    scope_dir.as_deref(),
                    config_path.parent().unwrap_or(std::path::Path::new("")),
                    status,
                    limit.unwrap_or(0),
                    json,
                )
            } else {
                list_issues(target.worktree, state, json)
            }
        }
        Action::View {
            target,
            number,
            json,
        } => view_issue(target.worktree, number, json),
        Action::Create {
            target,
            title,
            body,
            labels,
        } => create_issue(target.worktree, title, body, labels),
        Action::Comment {
            target,
            number,
            body,
        } => comment_issue(target.worktree, number, body),
        Action::Tracker { action } => super::issue_tracker::run(cfg, action, config_path),
        Action::Handoff { issue } => print_handoff(&issue),
    }
}

/// Resolve the same per-worktree state path printed by `just agent-context`.
pub(crate) fn issue_handoff_dir(root: &std::path::Path, issue: &str) -> Result<std::path::PathBuf> {
    issue_handoff_dir_at(root, issue, &handoff_state_home())
}

pub(crate) fn issue_handoff_dir_at(
    root: &std::path::Path,
    issue: &str,
    state_home: &std::path::Path,
) -> Result<std::path::PathBuf> {
    let issue = normalize_handoff_issue(issue)?;
    let root = crate::platform::without_verbatim_prefix(std::fs::canonicalize(root)?);
    let worktree_id = thegn_core::util::hex_lower(sha2::Sha256::digest(
        crate::platform::os_str_hash_bytes(root.as_os_str()),
    ));

    Ok(state_home
        .join("thegn/worktrees")
        .join(worktree_id)
        .join("pipeline")
        .join(issue))
}

pub(crate) fn handoff_state_home() -> std::path::PathBuf {
    if let Some(path) = std::env::var_os(HANDOFF_STATE_HOME_ENV)
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return path;
    }
    host_handoff_state_home()
}

pub(crate) fn host_handoff_state_home() -> std::path::PathBuf {
    // The instance-owned root outranks XDG_STATE_HOME, exactly as the sealed
    // sandbox's handoff validator resolves it (THE-4034).
    if let Some(path) = std::env::var_os(thegn_core::util::THEGN_STATE_DIR_ENV)
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return path;
    }
    let xdg = std::env::var_os("XDG_STATE_HOME").filter(|value| !value.is_empty());
    let configured = if cfg!(windows) {
        xdg.or_else(|| std::env::var_os("LOCALAPPDATA"))
    } else {
        xdg
    };
    if let Some(path) = configured
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return path;
    }
    let home = thegn_core::util::home();
    if cfg!(windows) {
        home.join("AppData/Local")
    } else {
        home.join(".local/state")
    }
}

fn normalize_handoff_issue(issue: &str) -> Result<String> {
    let issue = issue.to_ascii_uppercase();
    let suffix = issue.strip_prefix("THE-").unwrap_or_default();
    anyhow::ensure!(
        suffix
            .as_bytes()
            .first()
            .is_some_and(|first| (b'1'..=b'9').contains(first))
            && suffix.bytes().all(|byte| byte.is_ascii_digit()),
        "expected a Linear issue identifier such as THE-21"
    );
    Ok(issue)
}

pub(crate) fn handoff_issue_from_dispatch_id(issue_id: &str) -> Option<String> {
    if let Some((provider, issue)) = issue_id.split_once(':') {
        if provider.eq_ignore_ascii_case("linear") {
            normalize_handoff_issue(issue).ok()
        } else {
            None
        }
    } else {
        normalize_handoff_issue(issue_id).ok()
    }
}

pub(crate) fn print_handoff(issue: &str) -> Result<()> {
    let issue = normalize_handoff_issue(issue)?;
    let cwd = std::env::current_dir()?;
    let root = thegn_core::util::git_out_path(&cwd, &["rev-parse", "--show-toplevel"])?;
    let root = std::fs::canonicalize(root)?;
    let directory = issue_handoff_dir(&root, &issue)?;
    std::fs::create_dir_all(&directory)
        .map_err(|error| anyhow::Error::new(error).context(HandoffUnavailable))?;
    // The pipeline provisions this exact directory before starting the agent.
    // An existing directory can still be beneath a missing/read-only mount, so
    // verify that the returned handoff location is actually writable.
    let probe = directory.join(format!(".thegn-write-probe-{}", std::process::id()));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .map_err(|error| anyhow::Error::new(error).context(HandoffUnavailable))?;
    std::fs::remove_file(probe)
        .map_err(|error| anyhow::Error::new(error).context(HandoffUnavailable))?;
    outln!("{}", directory.display());
    Ok(())
}

/// The worktree's forge (the process `ForgeSet`, routed by origin host).
fn forges() -> std::sync::Arc<thegn_svc::forge::ForgeSet> {
    crate::forge_handle::get()
}

fn state_icon(state: &str) -> &'static str {
    match state {
        "OPEN" => "○",
        "CLOSED" => "●",
        _ => "◌",
    }
}

fn list_issues(worktree: Option<String>, state: String, json: bool) -> Result<()> {
    let loc = GitLoc::for_worktree(&resolve_worktree(worktree));
    match forges().for_loc(&loc).issue_list(&loc, &state) {
        Ok(issues) => {
            if json {
                super::emit_json(&issues)?;
            } else {
                print_issues(&issues);
            }
        }
        Err(e) => msg::die(&format!("list issues failed: {e}")),
    }
    Ok(())
}

/// Tracker-mode `issue list` (THE-57): the configured `[issues]` provider,
/// filtered by status/limit and emitted machine-readable — the door a
/// supervisor lists its next batch through. Provider-agnostic: the same
/// `IssueRouter` the panel and the control plane use.
///
/// Uses `list_per_provider`, not `list_issues`: the latter swallows every
/// per-account error into a `tracing::warn!`, and with `THEGN_LOG` unset no
/// sink is installed at all — so a 400 reached the user as `No issues found`
/// and exit 0 (THE-72). Here a failing account warns on stderr, and an
/// all-accounts-failed run exits non-zero. `--json` is unaffected: the array
/// still goes to stdout alone, so piping keeps working.
fn list_tracker_issues(
    cfg: &thegn_core::config::Config,
    dir: Option<&std::path::Path>,
    plugin_dir: &std::path::Path,
    status: Option<String>,
    limit: usize,
    json: bool,
) -> Result<()> {
    let router = tracker_router(cfg, dir);
    let skipped = skipped_plugin_issue_providers(cfg, plugin_dir);
    if !router.is_configured() {
        msg::die(&no_tracker_message(&skipped));
    }
    if let Some(note) = skipped_plugin_note(&skipped) {
        msg::warn(&note);
    }
    let statuses = status
        .as_deref()
        .map(parse_tracker_statuses)
        .transpose()?
        .unwrap_or_default();
    let filter = thegn_core::issue::IssueFilter {
        statuses,
        limit,
        ..Default::default()
    };
    let rt = tokio::runtime::Runtime::new()?;
    let per_provider = rt.block_on(router.list_per_provider(&filter));
    let total = per_provider.len();
    let mut failed = 0usize;
    let mut issues = Vec::new();
    for (account, provider, result) in per_provider {
        match append_tracker_listing(result, &mut issues) {
            Ok(()) => {}
            Err((partial, reason)) => {
                if !partial {
                    failed += 1;
                }
                msg::warn(&format!("{provider}/{account}: {reason}"));
            }
        }
    }
    // Every account failed ⇒ there is no answer to print. Exiting 0 with
    // `No issues found` here is the confident-wrong-answer this fixes.
    if total > 0 && failed == total {
        msg::die("list issues failed: every configured account errored (see above)");
    }
    if limit > 0 && issues.len() > limit {
        issues.truncate(limit);
    }
    if json {
        super::emit_json(&issues)?;
    } else if issues.is_empty() {
        outln!("No issues found");
    } else {
        for i in &issues {
            outln!(
                "{} {} {}",
                i.status.glyph(),
                i.number,
                terminal_field(&i.title)
            );
        }
    }
    Ok(())
}

/// Keep rows from a bounded provider listing while preserving the distinction
/// between a partial answer and an account that returned no usable answer.
fn append_tracker_listing(
    result: Result<Vec<thegn_core::issue::Issue>, thegn_svc::issue::IssueError>,
    issues: &mut Vec<thegn_core::issue::Issue>,
) -> Result<(), (bool, String)> {
    match result {
        Ok(mut rows) => {
            issues.append(&mut rows);
            Ok(())
        }
        Err(thegn_svc::issue::IssueError::PartialList {
            issues: mut rows,
            reason,
        }) => {
            issues.append(&mut rows);
            Err((true, format!("partial listing: {reason}")))
        }
        Err(error) => Err((false, error.to_string())),
    }
}

/// The directory whose repository overlay scopes tracker-mode `issue list`:
/// an explicit `--worktree` target when given, otherwise the current directory.
/// An explicit target must resolve to a git repository; the implicit cwd may
/// fall back to the global config when it is outside one.
fn tracker_scope_dir(worktree: Option<String>) -> Result<Option<std::path::PathBuf>> {
    match worktree {
        Some(worktree) => {
            let dir = resolve_worktree(Some(worktree));
            let root = thegn_core::repo::main_worktree(&dir)
                .with_context(|| format!("{} is not inside a git repository", dir.display()))?;
            Ok(Some(root))
        }
        None => Ok(std::env::current_dir().ok()),
    }
}

/// The router `issue list` queries: built from the `[issues]` config as
/// narrowed by the repo containing `dir` (global when `dir` is not in a repo).
pub(crate) fn tracker_router(
    cfg: &thegn_core::config::Config,
    dir: Option<&std::path::Path>,
) -> thegn_svc::issue::IssueRouter {
    let issues_cfg = crate::repo_issues::for_dir(cfg, dir);
    thegn_svc::issue::IssueRouter::from_config(&issues_cfg)
}

fn plugin_issue_providers(plugins: &[thegn_svc::plugin::LoadedPlugin]) -> Vec<String> {
    plugins
        .iter()
        .filter(|plugin| plugin.spec.enabled)
        .flat_map(|plugin| {
            plugin
                .spec
                .manifest
                .contributions
                .iter()
                .filter(|contribution| {
                    contribution.extension_point
                        == thegn_core::plugin_api::ExtensionPoint::IssueProvider
                })
                .map(|contribution| {
                    format!(
                        "{} ({})",
                        plugin.spec.manifest.id.as_str(),
                        contribution.label
                    )
                })
        })
        .collect()
}

/// Enabled plugin issue providers (`"<id> (<label>)"`) a standalone CLI router cannot use: they are served only by
/// the running UI. `config_dir` is the directory of the config file in effect (`--config` or the default).
pub(crate) fn skipped_plugin_issue_providers(
    cfg: &thegn_core::config::Config,
    config_dir: &std::path::Path,
) -> Vec<String> {
    let (plugins, _problems) = thegn_svc::plugin::discover(cfg, config_dir);
    plugin_issue_providers(&plugins)
}

/// Suffix for a failed issue fetch: names the plugin issue providers the CLI skipped, or "" when there are none.
pub(crate) fn plugin_fetch_hint(skipped: &[String]) -> String {
    if skipped.is_empty() {
        String::new()
    } else {
        format!(
            "; plugin issue provider(s) {} are only available in the running thegn UI",
            skipped.join(", ")
        )
    }
}

fn skipped_plugin_note(skipped: &[String]) -> Option<String> {
    if skipped.is_empty() {
        None
    } else {
        Some(format!(
            "skipped plugin issue provider(s) {}: plugin issue providers are served only by the running thegn UI; `thegn issue list` queries your [issues] accounts",
            skipped.join(", ")
        ))
    }
}

pub(crate) fn no_tracker_message(skipped: &[String]) -> String {
    let message = "no issue tracker configured (set [issues] providers/accounts)";
    if skipped.is_empty() {
        message.to_owned()
    } else {
        format!(
            "{message}; plugin issue provider(s) {} are only available in the running thegn UI",
            skipped.join(", ")
        )
    }
}

/// Parse a comma-separated tracker status list. An unknown name is refused:
/// dropping it could leave an empty filter, which lists every status.
fn parse_tracker_statuses(s: &str) -> Result<Vec<thegn_core::issue::IssueStatus>> {
    use thegn_core::issue::IssueStatus::{Backlog, Cancelled, Done, InProgress, Todo};
    let statuses = s
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(|p| match p {
            "backlog" => Ok(Backlog),
            "todo" => Ok(Todo),
            "in_progress" => Ok(InProgress),
            "done" => Ok(Done),
            "cancelled" => Ok(Cancelled),
            other => Err(crate::public_refusal(format!(
                "unknown --status {other:?}; expected backlog, todo, in_progress, done or cancelled"
            ))),
        })
        .collect::<Result<Vec<_>>>()?;
    if statuses.is_empty() {
        return Err(crate::public_refusal(
            "--status must name at least one status: backlog, todo, in_progress, done or cancelled",
        ));
    }
    Ok(statuses)
}

/// Split `--labels` on commas, dropping blank entries (`"a,,b"`, `"a,"`).
fn parse_labels(labels: Option<String>) -> Vec<String> {
    labels
        .map(|l| {
            l.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn print_issues(issues: &[Issue]) {
    if issues.is_empty() {
        outln!("No issues found");
        return;
    }
    for issue in issues {
        outln!(
            "{} #{} {}",
            state_icon(&issue.state),
            issue.number,
            terminal_field(&issue.title)
        );
    }
    outln!("\n{} issue(s)", issues.len());
}

fn view_issue(worktree: Option<String>, number: u64, json: bool) -> Result<()> {
    let loc = GitLoc::for_worktree(&resolve_worktree(worktree));
    match forges().for_loc(&loc).issue_get(&loc, number) {
        Ok(issue) => {
            if json {
                super::emit_json(&issue)?;
            } else {
                print_issue(&issue);
            }
        }
        Err(e) => msg::die(&format!("view issue failed: {e}")),
    }
    Ok(())
}

fn print_issue(issue: &Issue) {
    outln!(
        "{} #{} {}",
        state_icon(&issue.state),
        issue.number,
        terminal_field(&issue.title)
    );
    outln!("{}", terminal_field(&issue.url));
    if let Some(author) = &issue.author {
        outln!("Author: {}", terminal_field(author));
    }
    if let Some(created) = &issue.created_at {
        outln!("Created: {}", terminal_field(created));
    }
    if let Some(body) = &issue.body
        && !body.is_empty()
    {
        outln!("\n{}", thegn_core::terminal_text::log_text(body));
    }
}

fn terminal_field(value: &str) -> String {
    thegn_core::terminal_text::display_text(value).into_owned()
}

/// The `issue create` success line. The URL comes from the forge (or a proxy
/// in front of it), so it goes through `terminal_field` like the view path.
fn created_line(url: &str) -> String {
    format!("Issue created: {}", terminal_field(url))
}

fn create_issue(
    worktree: Option<String>,
    title: String,
    body: Option<String>,
    labels: Option<String>,
) -> Result<()> {
    let loc = GitLoc::for_worktree_op(&resolve_worktree(worktree), "issue create")
        .map_err(anyhow::Error::msg)?;
    let opts = CreateIssueOpts {
        title,
        body,
        labels: parse_labels(labels),
    };
    match forges().for_loc(&loc).issue_create(&loc, &opts) {
        Ok(issue) => outln!("{}", created_line(&issue.url)),
        Err(e) => msg::die(&format!("create issue failed: {e}")),
    }
    Ok(())
}

fn comment_issue(worktree: Option<String>, number: u64, body: String) -> Result<()> {
    let loc = GitLoc::for_worktree_op(&resolve_worktree(worktree), "issue comment")
        .map_err(anyhow::Error::msg)?;
    match forges().for_loc(&loc).issue_comment(&loc, number, &body) {
        Ok(()) => outln!("Comment added to issue #{number}"),
        Err(e) => msg::die(&format!("comment failed: {e}")),
    }
    Ok(())
}

#[cfg(test)]
mod issue_gitloc_tests {
    use super::*;
    use thegn_core::store::WorkspaceStore;

    #[test]
    fn created_line_strips_terminal_control_from_the_forge_url() {
        let line = created_line("https://forge.example/i/1\x1b]52;c;cHduZWQ=\x07\x1b[2J");
        assert!(line.starts_with("Issue created: https://forge.example/i/1"));
        assert!(
            !line.contains('\x1b'),
            "escape reached the terminal: {line:?}"
        );
        assert!(!line.contains('\x07'), "BEL reached the terminal: {line:?}");
    }

    #[test]
    fn create_issue_refuses_an_unrecognised_worktree_location() {
        let _state = crate::testenv::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let db = thegn_core::db::Db::open().unwrap();
        db.put_worktree(
            "repo/issue-create",
            &dir.path().to_string_lossy(),
            &dir.path().to_string_lossy(),
            "feature",
            Some("garbage"),
            None,
        )
        .unwrap();

        let result = create_issue(
            Some(dir.path().to_string_lossy().into_owned()),
            "t".into(),
            None,
            None,
        );
        assert!(matches!(result, Err(error)
            if format!("{error:#}").contains("issue create refused")));
    }

    #[test]
    fn comment_issue_refuses_an_unrecognised_worktree_location() {
        let _state = crate::testenv::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let db = thegn_core::db::Db::open().unwrap();
        db.put_worktree(
            "repo/issue-comment",
            &dir.path().to_string_lossy(),
            &dir.path().to_string_lossy(),
            "feature",
            Some("garbage"),
            None,
        )
        .unwrap();

        let result = comment_issue(
            Some(dir.path().to_string_lossy().into_owned()),
            1,
            "b".into(),
        );
        assert!(matches!(result, Err(error)
            if format!("{error:#}").contains("issue comment refused")));
    }
}

#[cfg(test)]
mod repo_scope_tests {
    use super::*;
    use crate::repo_issues::test_support::{overlay_repo, two_account_config};
    use thegn_core::plugin_api::{
        API_VERSION, CadenceHint, Contribution, ContributionId, ExtensionPoint, PluginId,
        PluginManifest, PluginMode, PluginSpec,
    };

    fn plugin(
        id: &str,
        contributions: Vec<(ExtensionPoint, &str)>,
        enabled: bool,
    ) -> thegn_svc::plugin::LoadedPlugin {
        thegn_svc::plugin::LoadedPlugin {
            spec: PluginSpec {
                manifest: PluginManifest {
                    id: PluginId::new(id),
                    name: id.into(),
                    version: "1.0.0".into(),
                    api: API_VERSION,
                    capabilities: Vec::new(),
                    contributions: contributions
                        .into_iter()
                        .enumerate()
                        .map(|(index, (extension_point, label))| Contribution {
                            id: ContributionId::new(format!("{id}.contribution{index}")),
                            extension_point,
                            label: label.into(),
                            surface: None,
                            cadence: CadenceHint::OnDemand,
                            metadata: Default::default(),
                            caps: serde_json::Value::Null,
                            chord: None,
                        })
                        .collect(),
                },
                command: vec!["true".into()],
                cwd: String::new(),
                env: Default::default(),
                timeout_secs: 5,
                scopes: vec![thegn_core::control::Scope::Exec],
                mode: PluginMode::Resident,
                enabled,
                background: false,
                trusted_native: false,
            },
            dir: None,
            trusted_native_ignored: false,
        }
    }

    #[test]
    fn issue_list_router_honours_repo_overlay_inside_and_global_outside() {
        let repo = overlay_repo();
        let cfg = two_account_config();
        let global = tracker_router(&cfg, None).provider_ids().len();
        assert_eq!(global, 2, "global config exposes both accounts");
        let inside = tracker_router(&cfg, Some(repo.path())).provider_ids().len();
        assert_eq!(inside, 1, "overlay restricts to the pinned account");
        let outside = tempfile::tempdir().unwrap();
        assert_eq!(
            tracker_router(&cfg, Some(outside.path()))
                .provider_ids()
                .len(),
            global
        );
    }

    #[test]
    fn tracker_list_scope_honours_an_explicit_worktree_flag() {
        let repo = overlay_repo();
        let cfg = two_account_config();
        let dir = tracker_scope_dir(Some(repo.path().to_string_lossy().into_owned())).unwrap();
        assert_eq!(
            tracker_router(&cfg, dir.as_deref()).provider_ids().len(),
            1,
            "an explicit --worktree must select that repo's issue overlay"
        );
    }

    #[test]
    fn tracker_list_scope_refuses_an_unresolved_explicit_worktree() {
        let outside = tempfile::tempdir().unwrap();
        let missing = outside.path().join("missing-checkout");
        let error = tracker_scope_dir(Some(missing.to_string_lossy().into_owned()))
            .unwrap_err()
            .to_string();
        assert!(error.contains("not inside a git repository"), "{error}");
    }

    #[test]
    fn tracker_status_filter_refuses_unknown_names() {
        use thegn_core::issue::IssueStatus::{InProgress, Todo};
        assert_eq!(
            parse_tracker_statuses("todo, in_progress").unwrap(),
            [Todo, InProgress]
        );
        // A typo must not silently become "no filter" (every status listed).
        let error = parse_tracker_statuses("in-progress")
            .unwrap_err()
            .to_string();
        assert!(error.contains("in-progress"), "{error}");
        assert!(parse_tracker_statuses("todo,bogus").is_err());
        assert_eq!(
            crate::user_error_message(&parse_tracker_statuses("in-progress").unwrap_err()),
            "unknown --status \"in-progress\"; expected backlog, todo, in_progress, done or cancelled"
        );
        let blank = parse_tracker_statuses(" , \t,").unwrap_err();
        assert_eq!(
            crate::user_error_message(&blank),
            "--status must name at least one status: backlog, todo, in_progress, done or cancelled"
        );
    }

    #[test]
    fn issue_create_labels_drop_blank_entries() {
        assert_eq!(parse_labels(Some("bug, ,ui,".into())), ["bug", "ui"]);
        assert!(parse_labels(Some(String::new())).is_empty());
        assert!(parse_labels(None).is_empty());
    }

    #[test]
    fn partial_tracker_listing_keeps_rows_without_counting_as_failed_account() {
        let row = thegn_core::issue::Issue {
            id: "linear:THE-1".into(),
            number: "THE-1".into(),
            ..Default::default()
        };
        let mut issues = Vec::new();
        let result = append_tracker_listing(
            Err(thegn_svc::issue::IssueError::PartialList {
                issues: vec![row.clone()],
                reason: "caller limit reached",
            }),
            &mut issues,
        );

        assert_eq!(issues, [row]);
        assert_eq!(
            result,
            Err((true, "partial listing: caller limit reached".into()))
        );
    }

    #[test]
    fn plugin_issue_providers_lists_enabled_issue_provider_contributions() {
        let plugins = [
            plugin("demo", vec![(ExtensionPoint::IssueProvider, "Demo")], true),
            plugin(
                "multi",
                vec![
                    (ExtensionPoint::IssueProvider, "First"),
                    (ExtensionPoint::IssueProvider, "Second"),
                ],
                true,
            ),
        ];

        assert_eq!(
            plugin_issue_providers(&plugins),
            vec!["demo (Demo)", "multi (First)", "multi (Second)"]
        );
    }

    #[test]
    fn plugin_issue_providers_ignores_disabled_plugins_and_other_extension_points() {
        let plugins = [
            plugin(
                "disabled",
                vec![(ExtensionPoint::IssueProvider, "Hidden")],
                false,
            ),
            plugin(
                "other",
                vec![
                    (ExtensionPoint::PaletteAction, "Palette"),
                    (ExtensionPoint::StatusBarSegment, "Status"),
                ],
                true,
            ),
        ];

        assert!(plugin_issue_providers(&plugins).is_empty());
    }

    #[test]
    fn skipped_plugin_note_names_every_skipped_provider() {
        let skipped = vec!["demo (Demo)".to_owned(), "multi (First)".to_owned()];

        assert_eq!(
            skipped_plugin_note(&skipped).as_deref(),
            Some(
                "skipped plugin issue provider(s) demo (Demo), multi (First): plugin issue providers are served only by the running thegn UI; `thegn issue list` queries your [issues] accounts"
            )
        );
    }

    #[test]
    fn skipped_plugin_note_is_none_without_plugin_providers() {
        assert_eq!(skipped_plugin_note(&[]), None);
    }

    #[test]
    fn no_tracker_message_names_skipped_plugin_providers() {
        let old = "no issue tracker configured (set [issues] providers/accounts)";
        assert_eq!(no_tracker_message(&[]), old);

        let message = no_tracker_message(&["demo (Demo)".to_owned(), "other (Other)".to_owned()]);
        assert!(message.contains(old));
        assert!(message.contains("demo (Demo)"));
        assert!(message.contains("other (Other)"));
    }

    #[test]
    fn plugin_fetch_hint_names_every_skipped_provider() {
        let hint = plugin_fetch_hint(&["demo (Demo)".into(), "multi (First)".into()]);

        assert!(hint.contains("demo (Demo)"), "{hint}");
        assert!(hint.contains("multi (First)"), "{hint}");
        assert!(
            hint.contains("only available in the running thegn UI"),
            "{hint}"
        );
    }

    #[test]
    fn plugin_fetch_hint_is_empty_without_plugin_providers() {
        assert_eq!(plugin_fetch_hint(&[]), "");
    }

    #[test]
    fn issue_handoff_dir_matches_the_canonical_worktree_layout() {
        let _state = crate::testenv::IsolatedState::new();
        let root = tempfile::tempdir().expect("temporary worktree");
        let canonical = std::fs::canonicalize(root.path()).expect("canonical worktree");
        let directory = issue_handoff_dir(root.path(), "the-3117").expect("handoff path");

        assert_eq!(
            directory.file_name().and_then(std::ffi::OsStr::to_str),
            Some("THE-3117")
        );
        assert_eq!(
            directory
                .parent()
                .and_then(std::path::Path::file_name)
                .and_then(std::ffi::OsStr::to_str),
            Some("pipeline")
        );
        assert!(directory.starts_with(thegn_core::util::xdg_state_home().join("thegn/worktrees")));
        assert!(!directory.starts_with(&canonical));
    }

    #[test]
    fn issue_handoff_rejects_non_linear_or_zero_identifiers() {
        for issue in ["THE-0", "THE-01", "ABC-12", "THE-12x", "THE-"] {
            assert!(normalize_handoff_issue(issue).is_err(), "{issue}");
        }
        assert_eq!(
            normalize_handoff_issue("the-12").expect("valid issue"),
            "THE-12"
        );
    }

    #[test]
    fn pipeline_dispatch_identity_selects_only_linear_the_issues() {
        assert_eq!(
            handoff_issue_from_dispatch_id("linear:THE-9").as_deref(),
            Some("THE-9")
        );
        assert_eq!(
            handoff_issue_from_dispatch_id("THE-9").as_deref(),
            Some("THE-9")
        );
        assert_eq!(handoff_issue_from_dispatch_id("linear:OTHER-9"), None);
        assert_eq!(handoff_issue_from_dispatch_id("jira:THE-9"), None);
    }
}
