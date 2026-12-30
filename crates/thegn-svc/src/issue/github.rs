//! GitHub Issues backend via the `gh` CLI.
//!
//! Uses the same subprocess pattern as `thegn_core::github` — always works
//! as long as `gh` is authenticated, even without native GitHub credentials.

use serde::Deserialize;
use std::process::Command;

use super::gh_run::{self, Limits, RunError};
use thegn_core::issue::{
    Issue, IssueComment, IssueDetail, IssueDraft, IssueFilter, IssuePatch, IssuePriority,
    IssueStatus,
};
use thegn_core::secret_env;

use super::{IssueBackend, IssueError};
use futures_util::future::BoxFuture;

const GH_LIST_CAP: usize = 100;

fn effective_issue_limit(limit: usize) -> usize {
    if limit == 0 { GH_LIST_CAP + 1 } else { limit }
}

pub struct GitHubIssuesBackend {
    extra_flags: Vec<String>,
    /// Working directory for `gh` invocations. Without it, any call that lacks
    /// an explicit `--repo` resolves against the *process* cwd — one fixed repo
    /// for the whole session — so callers should anchor the backend to the
    /// worktree they're fetching for.
    dir: Option<std::path::PathBuf>,
    /// Program override, set only by tests that substitute a fake; `None`
    /// runs the real `gh`.
    program: Option<std::ffi::OsString>,
    limits: Limits,
    #[cfg(test)]
    gh_host_override: Option<Option<String>>,
}

impl GitHubIssuesBackend {
    pub fn new(extra_flags: Vec<String>) -> Self {
        GitHubIssuesBackend {
            extra_flags,
            dir: None,
            program: None,
            limits: Limits::default(),
            #[cfg(test)]
            gh_host_override: None,
        }
    }

    /// Anchor `gh` invocations to `dir` (see the field doc).
    pub fn set_dir(&mut self, dir: Option<std::path::PathBuf>) {
        self.dir = dir;
    }

    /// Run `gh` on the bounded blocking runner (deadline, byte caps, process
    /// group kill, concurrency bound); errors are classified and redacted.
    async fn gh(&self, args: &[&str]) -> Result<String, IssueError> {
        thegn_core::remote_tripwire::note(
            thegn_core::remote_tripwire::Forbidden::Forge,
            std::panic::Location::caller(),
        );
        let mut cmd = match &self.program {
            Some(p) => Command::new(p),
            None => Command::new("gh"),
        };
        cmd.args(args);
        secret_env::grant(&mut cmd, secret_env::GH_TOKEN_VARS);
        if let Some(dir) = &self.dir {
            cmd.current_dir(dir);
        }
        super::http::note_dispatch();
        match gh_run::run(cmd, self.limits).await {
            Ok(out) => Ok(out),
            Err(RunError::NotInstalled) => Err(IssueError::Subprocess(
                "gh is not installed or not on PATH".into(),
            )),
            Err(RunError::Io(e)) => Err(IssueError::Subprocess(gh_run::redact(&e))),
            Err(RunError::Timeout) => Err(IssueError::Timeout("gh did not finish in time")),
            Err(RunError::Truncated) => {
                Err(IssueError::BodyLimit("gh output exceeded the size cap"))
            }
            Err(RunError::Cancelled) => Err(IssueError::Subprocess("gh call cancelled".into())),
            Err(RunError::Exit { code, stderr }) => {
                let msg = gh_run::redact(&stderr);
                if is_auth_failure_stderr(&stderr) {
                    Err(IssueError::Auth(msg))
                } else {
                    let code = code.map_or_else(|| "signal".to_owned(), |c| c.to_string());
                    Err(IssueError::Api(format!("gh exited {code}: {msg}")))
                }
            }
        }
    }

    /// The single `--repo` the configured flags select, if any. Understands
    /// `--repo X`, `--repo=X`, `-R X`, `-R=X` and attached `-RX`; every value
    /// is validated, and repeated flags that disagree are rejected rather than
    /// letting the last silently win. This is the one parser every scope
    /// decision goes through.
    fn configured_repo(&self) -> Result<Option<String>, IssueError> {
        let mut found: Option<String> = None;
        let mut flags = self.extra_flags.iter();
        while let Some(flag) = flags.next() {
            let repo = if let Some(r) = flag.strip_prefix("--repo=") {
                r
            } else if flag == "--repo" || flag == "-R" {
                flags.next().map(String::as_str).ok_or_else(|| {
                    IssueError::Parse("GitHub --repo/-R flag requires owner/repo".into())
                })?
            } else if let Some(r) = flag.strip_prefix("-R") {
                r.strip_prefix('=').unwrap_or(r)
            } else {
                continue;
            };
            super::identity::github_repo(repo).map_err(IssueError::Parse)?;
            agree(&mut found, repo)?;
        }
        Ok(found)
    }

    /// Resolve the repository one operation targets: explicit (draft override
    /// or issue identity) > configured `--repo` > worktree inference (`dir`).
    /// An operation with none of these (and `require_scope`) fails closed
    /// instead of resolving against the process cwd.
    fn resolve_scope(
        &self,
        explicit: Option<&str>,
        require_scope: bool,
    ) -> Result<Option<String>, IssueError> {
        let configured = self.configured_repo()?;
        let repo = match explicit.filter(|r| !r.is_empty()) {
            Some(r) => {
                super::identity::github_repo(r).map_err(IssueError::Parse)?;
                Some(r.to_owned())
            }
            None => configured,
        };
        if repo.is_none() && self.dir.is_none() && require_scope {
            return Err(IssueError::Policy(
                "GitHub operation has no repository scope (set a repo or anchor a worktree)",
            ));
        }
        Ok(repo)
    }

    fn validate_extra_flags(&self) -> Result<(), IssueError> {
        self.configured_repo().map(|_| ())
    }

    /// Resolve the repository authority that this invocation actually asked
    /// `gh` to use. A scoped filter and a configured `--repo` flag must agree;
    /// disagreement is rejected rather than left to argv order.
    /// Response URLs are checked against this admitted authority; they never
    /// get to choose their own host.
    fn effective_repo(&self, filter_repo: Option<&str>) -> Result<Option<String>, IssueError> {
        let mut selected = self.configured_repo()?;
        if let Some(filter) = filter_repo.filter(|r| !r.is_empty()) {
            super::identity::github_repo(filter).map_err(IssueError::Parse)?;
            agree(&mut selected, filter)?;
        }
        Ok(selected)
    }

    #[cfg(test)]
    fn effective_host(&self, filter_repo: Option<&str>) -> Result<Option<String>, IssueError> {
        let repo = self.effective_repo(filter_repo)?;
        self.host_for_repo(repo.as_deref())
    }

    /// The host response URLs must carry for an invocation scoped to `repo`.
    /// A host-qualified repo or `GH_HOST` decides it; an unqualified repo means
    /// github.com. With no repo at all, `gh` resolves the repository from the
    /// anchored worktree's git remotes, so the expected host comes from those
    /// same remotes (a GitHub Enterprise worktree without `GH_HOST`) instead
    /// of assuming github.com and rejecting every row.
    async fn expected_host(&self, repo: Option<&str>) -> Result<Option<String>, IssueError> {
        let host = self.host_for_repo(repo)?;
        if host.is_some() || repo.is_some() {
            return Ok(host);
        }
        match &self.dir {
            Some(dir) => Ok(worktree_remote_host(dir, self.program.as_deref()).await),
            None => Ok(None),
        }
    }

    fn host_for_repo(&self, repo: Option<&str>) -> Result<Option<String>, IssueError> {
        if let Some(repo) = repo {
            let parts: Vec<&str> = repo.split('/').collect();
            if let [host, _, _] = parts.as_slice() {
                return Ok(Some((*host).to_owned()));
            }
        }
        #[cfg(test)]
        let host = self
            .gh_host_override
            .clone()
            .unwrap_or_else(|| std::env::var("GH_HOST").ok().filter(|h| !h.is_empty()));
        #[cfg(not(test))]
        let host = std::env::var("GH_HOST").ok().filter(|h| !h.is_empty());
        if let Some(host) = host.as_deref() {
            super::identity::github_host_for_url(host).map_err(IssueError::Parse)?;
        }
        Ok(host)
    }
}

/// Short bound for the local `git remote -v` / `git config` / `ssh -G` lookups behind
/// `GitHubIssuesBackend::expected_host`; neither touches the network.
const LOCAL_LOOKUP_LIMITS: Limits = Limits {
    timeout: std::time::Duration::from_secs(5),
    max_stdout: 64 * 1024,
    max_stderr: 4 * 1024,
};

/// Whether `gh` stderr reports a definite authentication failure rather than
/// a timeout or a transient transport/API error.
fn is_auth_failure_stderr(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("gh auth login")
        || lower.contains("http 401")
        || lower.contains("authentication")
        || lower.contains("not logged in")
}

/// Whether a `gh auth status --hostname` run proves the host has no usable
/// authentication. Timeouts, I/O errors and other nonzero exits can be
/// transient network failures and must be retried for later remotes.
fn auth_status_confirms_no_auth(err: &RunError) -> bool {
    match err {
        RunError::Exit { stderr, .. } => is_auth_failure_stderr(stderr),
        _ => false,
    }
}

/// The non-github.com host `gh` would resolve the repository in `dir` to, or
/// `None` (github.com, or nothing usable) to keep the default. Uses
/// `git remote -v`, which applies Git URL rewrites like `gh`'s remote reader,
/// and asks `gh` to filter remotes by configured authentication before
/// applying its remote priority.
async fn worktree_remote_host(
    dir: &std::path::Path,
    gh_program: Option<&std::ffi::OsStr>,
) -> Option<String> {
    worktree_remote_host_with_ssh(dir, gh_program, std::ffi::OsStr::new("ssh")).await
}

async fn worktree_remote_host_with_ssh(
    dir: &std::path::Path,
    gh_program: Option<&std::ffi::OsStr>,
    ssh_program: &std::ffi::OsStr,
) -> Option<String> {
    // `git_cmd` scrubs inherited GIT_DIR & co so the lookup reads `dir`'s repo.
    let mut git = thegn_core::util::git_cmd(dir);
    git.args(["remote", "-v"]);
    let remote_output = gh_run::run(git, LOCAL_LOOKUP_LIMITS).await.ok()?;
    let mut git = thegn_core::util::git_cmd(dir);
    git.args(["config", "--get-regexp", r"^remote\..*\.gh-resolved$"]);
    let resolved_output = gh_run::run(git, LOCAL_LOOKUP_LIMITS)
        .await
        .unwrap_or_default();
    // Remotes commonly share one host (origin, upstream and forks). Remember
    // only definitive unauthenticated-host answers (not timeouts or transient
    // errors), and only after `ssh -G` resolved an SSH alias, so a failed
    // resolution is retried for later remotes. An SSH name may be an
    // `ssh_config` alias, so it is compared exactly.
    let mut rejected: Vec<(String, bool)> = Vec::new();
    for url in pick_gh_remote_candidates(&remote_output, &resolved_output) {
        let (mut host, ssh) = match remote_url_host(&url) {
            Some(remote) => remote,
            None => continue,
        };
        let probe = if ssh {
            (host.clone(), true)
        } else {
            (host.to_ascii_lowercase(), false)
        };
        if rejected.contains(&probe) {
            continue;
        }
        let mut probe_host_resolved = !ssh;
        if ssh {
            let mut cmd = Command::new(ssh_program);
            cmd.args(["-G", "--", &host]).current_dir(dir);
            if let Ok(out) = gh_run::run(cmd, LOCAL_LOOKUP_LIMITS).await
                && let Some(resolved) = out
                    .lines()
                    .find_map(|line| line.strip_prefix("hostname "))
                    .map(str::trim)
                    .filter(|h| !h.is_empty())
            {
                host = resolved.to_owned();
                probe_host_resolved = true;
            }
        }
        thegn_core::remote_tripwire::note(
            thegn_core::remote_tripwire::Forbidden::Forge,
            std::panic::Location::caller(),
        );
        let mut cmd = match gh_program {
            Some(program) => Command::new(program),
            None => Command::new("gh"),
        };
        cmd.args(["auth", "status", "--hostname", &host])
            .current_dir(dir);
        secret_env::grant(&mut cmd, secret_env::GH_TOKEN_VARS);
        let host_is_default = matches!(
            host.to_ascii_lowercase().as_str(),
            "github.com" | "ssh.github.com"
        );
        if host_is_default {
            return normalize_remote_host(&host);
        }
        match gh_run::run(cmd, LOCAL_LOOKUP_LIMITS).await {
            Ok(_) => return normalize_remote_host(&host),
            Err(err) if probe_host_resolved && auth_status_confirms_no_auth(&err) => {
                rejected.push(probe);
            }
            Err(_) => {}
        }
    }
    None
}

/// From `git remote -v` output, URLs of remotes `gh` may resolve the repository
/// from. URLs are already rewritten by Git. Marked `gh-resolved` remotes win,
/// then `upstream`, `github`, `origin`, and remaining remotes in listed order.
fn pick_gh_remote_candidates(remotes: &str, resolved: &str) -> Vec<String> {
    let mut urls: Vec<(&str, &str)> = Vec::new();
    let mut resolved_names = Vec::new();
    for line in resolved.lines() {
        if let Some((key, _)) = line.split_once(' ')
            && let Some(name) = key
                .strip_prefix("remote.")
                .and_then(|rest| rest.strip_suffix(".gh-resolved"))
        {
            resolved_names.push(name);
        }
    }
    for line in remotes.lines() {
        let mut fields = line.split_whitespace();
        let Some(name) = fields.next() else {
            continue;
        };
        let Some(url) = fields.next() else {
            continue;
        };
        if !urls.iter().any(|(existing, _)| *existing == name) {
            urls.push((name, url));
        }
    }
    let rank = |name: &str| {
        let by_name = match name {
            "upstream" => 1,
            "github" => 2,
            "origin" => 3,
            _ => 4,
        };
        if resolved_names.contains(&name) {
            0
        } else {
            by_name
        }
    };
    // Stable sort: equal ranks keep config order.
    urls.sort_by_key(|(name, _)| rank(name));
    urls.into_iter().map(|(_, url)| url.to_owned()).collect()
}

/// The host of a git remote URL and whether it is reached over SSH (so the
/// name may be an `ssh_config` alias). Handles `scheme://[user@]host[:port]/…`
/// and scp-like `[user@]host:path`; local paths yield `None`.
fn remote_url_host(url: &str) -> Option<(String, bool)> {
    if url.contains("://") {
        let parsed = reqwest::Url::parse(url).ok()?;
        let ssh = match parsed.scheme() {
            "https" | "http" | "git" => false,
            "ssh" | "git+ssh" | "ssh+git" => true,
            _ => return None,
        };
        let host = parsed.host_str().filter(|h| !h.is_empty())?;
        return Some((host.to_owned(), ssh));
    }
    // scp-like syntax requires the ':' before any '/' (else it's a path).
    let (authority, _) = url.split_once(':')?;
    if authority.contains('/') {
        return None;
    }
    let host = authority.rsplit('@').next().filter(|h| !h.is_empty())?;
    Some((host.to_owned(), true))
}

/// Lower-case and validate a remote host; github.com (and its SSH-over-443
/// alias) maps to `None` so the default path is unchanged.
fn normalize_remote_host(host: &str) -> Option<String> {
    let host = host.trim().to_ascii_lowercase();
    if matches!(host.as_str(), "github.com" | "ssh.github.com") {
        return None;
    }
    super::identity::github_host_for_url(&host).ok()?;
    Some(host)
}

/// Shared local title check for create and update: `gh --title` takes one
/// line, and an empty title is rejected remotely anyway.
fn validate_title(title: &str) -> Result<(), IssueError> {
    if title.trim().is_empty() || title.chars().any(char::is_control) {
        return Err(IssueError::Policy(
            "issue title must be non-empty single-line text",
        ));
    }
    Ok(())
}

/// Record `repo` as the selected scope, rejecting a different earlier one.
fn agree(found: &mut Option<String>, repo: &str) -> Result<(), IssueError> {
    match found {
        Some(prev) if !prev.eq_ignore_ascii_case(repo) => Err(IssueError::Parse(
            "conflicting GitHub repository scopes (--repo flags or filter disagree)".into(),
        )),
        Some(_) => Ok(()),
        None => {
            *found = Some(repo.to_owned());
            Ok(())
        }
    }
}

// ---- JSON shapes from `gh issue list --json` --------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhIssue {
    number: u64,
    title: String,
    state: String,
    body: Option<String>,
    #[serde(default)]
    assignees: Vec<GhUser>,
    #[serde(default)]
    labels: Vec<GhLabel>,
    url: String,
    updated_at: Option<String>,
}

#[derive(Deserialize)]
struct GhUser {
    login: String,
}

#[derive(Deserialize)]
struct GhLabel {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhComment {
    body: String,
    author: Option<GhActor>,
    created_at: Option<String>,
}

#[derive(Deserialize)]
struct GhActor {
    login: String,
}

fn parse_ms(s: Option<&str>) -> i64 {
    s.map_or(0, |value| {
        chrono::DateTime::parse_from_rfc3339(value).map_or(0, |dt| dt.timestamp_millis())
    })
}

/// Extract `owner/repo` from a GitHub issue/PR URL.  The authority is parsed
/// structurally so a lookalike such as `github.com.attacker/…` cannot become a
/// repository. `GH_HOST` keeps the `gh` CLI's enterprise host convention.
fn issue_repo_number_from_url(
    url: &str,
    configured_host: Option<&str>,
) -> Option<(String, String)> {
    let parsed = match reqwest::Url::parse(url) {
        Ok(parsed) => parsed,
        Err(_) => return None,
    };
    // Query and fragment are part of a public browse URL; they do not
    // change the admitted authority or repository path.
    if !matches!(parsed.scheme(), "https" | "http")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
    {
        return None;
    }
    let host = parsed.host_str()?;
    let expected = configured_host.unwrap_or("github.com").trim();
    if super::identity::github_host_for_url(expected).is_err()
        || !host.eq_ignore_ascii_case(expected)
    {
        return None;
    }
    let parts: Vec<&str> = parsed.path_segments()?.collect();
    if parts.len() != 4 || !matches!(parts[2], "issues" | "pull") {
        return None;
    }
    if parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    let repo = if configured_host.is_some() && !host.eq_ignore_ascii_case("github.com") {
        format!("{host}/{}/{}", parts[0], parts[1])
    } else {
        format!("{}/{}", parts[0], parts[1])
    };
    if super::identity::github_repo(&repo).is_err()
        || super::identity::github_number(parts[3]).is_err()
    {
        return None;
    }
    Some((repo, parts[3].to_string()))
}

#[cfg(test)]
fn repo_from_url_with_host(url: &str, configured_host: Option<&str>) -> Option<String> {
    issue_repo_number_from_url(url, configured_host).map(|(repo, _)| repo)
}

fn validated_repo_number_from_url(
    url: &str,
    expected_host: Option<&str>,
) -> Result<(String, String), IssueError> {
    issue_repo_number_from_url(url, expected_host).ok_or_else(|| {
        IssueError::Parse("GitHub issue URL is not a valid configured host/repo issue route".into())
    })
}

/// Split an issue id back into `(Some(owner/repo), number)`. Accepts both the
/// scoped `github:owner/repo#42` form (carries the repo so get/close/edit hit
/// the right repo) and the legacy bare `github:42` / `42` form (no repo).
fn split_id(id: &str) -> Result<(Option<&str>, &str), IssueError> {
    let body = id.strip_prefix("github:").unwrap_or(id);
    match body.rsplit_once('#') {
        Some((repo, number)) if !repo.is_empty() => {
            super::identity::github_repo(repo).map_err(IssueError::Parse)?;
            super::identity::github_number(number).map_err(IssueError::Parse)?;
            Ok((Some(repo), number))
        }
        Some(_) => Err(IssueError::Parse("malformed scoped GitHub issue id".into())),
        None => {
            super::identity::github_number(body).map_err(IssueError::Parse)?;
            Ok((None, body))
        }
    }
}

fn gh_issue_to_domain_with_host(
    gi: GhIssue,
    configured_host: Option<&str>,
) -> Result<Issue, IssueError> {
    let number = gi.number.to_string();
    super::identity::github_number(&number).map_err(IssueError::Parse)?;
    let status = match gi.state.as_str() {
        "CLOSED" => IssueStatus::Done,
        _ => IssueStatus::Todo,
    };
    // Carry owner/repo in the id (`github:owner/repo#N`) so later get/update/
    // search can pass `--repo` and never resolve `gh` against the process cwd —
    // which could close the wrong repo's issue. An unparseable response URL is
    // rejected above rather than downgraded to an unscoped number.
    let (repo, url_number) = issue_repo_number_from_url(&gi.url, configured_host)
        .ok_or_else(|| IssueError::Parse("GitHub issue URL has invalid authority/route".into()))?;
    if url_number != number {
        return Err(IssueError::Parse(
            "GitHub issue number does not match its response URL".into(),
        ));
    }
    Ok(Issue {
        id: format!("github:{repo}#{number}"),
        number: number.clone(),
        provider: "github".into(),
        title: gi.title,
        body: gi.body,
        status,
        priority: IssuePriority::None,
        assignees: gi.assignees.into_iter().map(|u| u.login).collect(),
        labels: gi.labels.into_iter().map(|l| l.name).collect(),
        url: gi.url,
        branch_hint: None,
        updated_at_ms: parse_ms(gi.updated_at.as_deref()),
        // GitHub issues have no native due-date field (milestones carry one,
        // but a milestone date is not an issue deadline) — `due_at_ms` stays
        // `None`, so the `overdue` notification kind never fires for GitHub.
        ..Default::default()
    })
}

/// `gh issue view --json labels` fetches one page of labels.
const GH_LABEL_PAGE: usize = 100;

/// Most labels the paginated follow-up keeps; more reads as incomplete.
const GH_LABEL_FOLLOW_CAP: usize = 1000;

/// gh's own repository placeholder, resolved from the git checkout it runs in.
const GH_REPO_PLACEHOLDER: &str = "{owner}/{repo}";

/// A full first page may be truncated, so only then is the paginated label
/// follow-up worth its extra `gh api` call.
fn labels_need_follow_up(count: usize) -> bool {
    count >= GH_LABEL_PAGE
}

/// argv for the paginated label follow-up. A scoped repo is addressed
/// explicitly (an enterprise `host/owner/repo` scope adds `--hostname`);
/// without one, gh's `{owner}/{repo}` placeholder resolves against the
/// anchored worktree `gh` runs in, the same repo `gh issue view` used.
fn labels_follow_up_args(repo: Option<&str>, number: &str) -> Vec<String> {
    let mut args = vec!["api".to_owned(), "--paginate".to_owned()];
    let path_repo = match repo.map(|r| r.split('/').collect::<Vec<_>>()) {
        Some(parts) => match parts.as_slice() {
            [host, owner, name] => {
                args.extend(["--hostname".to_owned(), (*host).to_owned()]);
                format!("{owner}/{name}")
            }
            _ => parts.join("/"),
        },
        None => GH_REPO_PLACEHOLDER.to_owned(),
    };
    args.push(format!(
        "repos/{path_repo}/issues/{number}/labels?per_page={GH_LABEL_PAGE}"
    ));
    args.extend(["--jq".to_owned(), ".[].name".to_owned()]);
    args
}

/// Fold the follow-up's newline-separated names over the first page. Success
/// replaces the list and reads as complete; more than `cap` names keeps the
/// first `cap` as incomplete. A failed or empty follow-up keeps the first page
/// as incomplete: labels are display data, so this never fails the read.
fn merge_followed_labels(
    first: Vec<String>,
    followed: Result<String, IssueError>,
    cap: usize,
) -> (Vec<String>, bool) {
    let text = match followed {
        Ok(text) => text,
        Err(error) => {
            tracing::debug!(%error, "GitHub label follow-up failed; labels incomplete");
            return (first, false);
        }
    };
    let mut names = text
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .filter(|line| !line.trim().is_empty())
        .take(cap.saturating_add(1))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if names.is_empty() {
        tracing::debug!("GitHub label follow-up returned no labels; keeping the first page");
        return (first, false);
    }
    if names.len() > cap {
        names.truncate(cap);
        return (names, false);
    }
    (names, true)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhIssueDetail {
    #[serde(flatten)]
    issue: GhIssue,
    #[serde(default)]
    comments: Vec<GhComment>,
}

fn parse_issue_detail(json: &str, expected_host: Option<&str>) -> Result<IssueDetail, IssueError> {
    let detail: GhIssueDetail =
        serde_json::from_str(json).map_err(|e| IssueError::Parse(e.to_string()))?;
    let label_count = detail.issue.labels.len();
    let comments = detail
        .comments
        .into_iter()
        .map(|c| IssueComment {
            author: c
                .author
                .map(|a| a.login)
                .unwrap_or_else(|| "unknown".into()),
            body: c.body,
            created_at_ms: parse_ms(c.created_at.as_deref()),
        })
        .collect();
    Ok(IssueDetail {
        issue: gh_issue_to_domain_with_host(detail.issue, expected_host)?,
        comments,
        // gh preloads every comment page when the comments field is requested.
        comments_complete: true,
        // gh fetches one page of 100 labels; a full page may be truncated
        // until `get_issue`'s paginated follow-up reads the rest.
        labels_complete: !labels_need_follow_up(label_count),
    })
}

const GH_LIST_FIELDS: &str = "number,title,state,body,assignees,labels,url,updatedAt";

fn requested_github_fields(patch: &IssuePatch) -> Vec<&'static str> {
    let mut fields = Vec::new();
    if patch.status.is_some() {
        fields.push("status");
    }
    if patch.title.is_some() {
        fields.push("title");
    }
    fields
}

impl IssueBackend for GitHubIssuesBackend {
    fn provider_id(&self) -> &str {
        "github"
    }

    fn caps(&self) -> super::IssueCaps {
        super::IssueCaps {
            patch_status: true,
            patch_title: true,
            ..Default::default()
        }
    }

    fn list_issues<'a>(
        &'a self,
        filter: &'a IssueFilter,
    ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
        Box::pin(async move {
            let scope = self.effective_repo(filter.repo.as_deref())?;
            let expected_host = self.expected_host(scope.as_deref()).await?;
            let limit_str = effective_issue_limit(filter.limit).to_string();
            let mut args: Vec<&str> = vec![
                "issue",
                "list",
                "--json",
                GH_LIST_FIELDS,
                "--limit",
                &limit_str,
            ];
            if filter.assignee_me {
                args.extend(["--assignee", "@me"]);
            }
            // Scope to a single repo (the repo-scoped "My Work" feed). Without this,
            // `gh issue list` falls back to the process cwd's repo, which is not the
            // active worktree — so unscoped fetches leak issues from other repos.
            if let Some(repo) = filter.repo.as_deref().filter(|r| !r.is_empty()) {
                super::identity::github_repo(repo).map_err(IssueError::Parse)?;
                args.extend(["--repo", repo]);
            }
            // Include extra flags configured by the user.
            self.validate_extra_flags()?;
            let extra: Vec<&str> = self.extra_flags.iter().map(|s| s.as_str()).collect();
            args.extend(extra);

            let json = self.gh(&args).await?;
            let mut issues: Vec<GhIssue> =
                serde_json::from_str(&json).map_err(|e| IssueError::Parse(e.to_string()))?;
            let capped = filter.limit == 0 && issues.len() > GH_LIST_CAP;
            if capped {
                issues.truncate(GH_LIST_CAP);
            }
            let mapped = issues
                .into_iter()
                .map(|issue| gh_issue_to_domain_with_host(issue, expected_host.as_deref()))
                .collect::<Result<Vec<_>, _>>()?;
            if capped {
                return Err(IssueError::PartialList {
                    issues: mapped,
                    reason: "GitHub issue listing reached the 100-issue cap",
                });
            }
            Ok(mapped)
        })
    }

    fn get_issue<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<IssueDetail, IssueError>> {
        Box::pin(async move {
            let (id_repo, number) = split_id(id)?;
            let scoped = self.resolve_scope(id_repo, true)?;
            let repo = scoped.as_deref();
            let expected_host = self.expected_host(repo).await?;
            let mut args: Vec<&str> = vec![
                "issue",
                "view",
                number,
                "--json",
                "number,title,state,body,assignees,labels,url,updatedAt,comments",
            ];
            if let Some(repo) = repo {
                args.extend(["--repo", repo]);
            }
            let json = self.gh(&args).await?;
            let mut detail = parse_issue_detail(&json, expected_host.as_deref())?;
            // `resolve_scope(.., true)` guarantees a repo or an anchored dir,
            // so an unscoped follow-up resolves `{owner}/{repo}` in that dir.
            if labels_need_follow_up(detail.issue.labels.len()) {
                let follow_args = labels_follow_up_args(repo, number);
                let follow_argv = follow_args.iter().map(String::as_str).collect::<Vec<_>>();
                let followed = self.gh(&follow_argv).await;
                let first = std::mem::take(&mut detail.issue.labels);
                (detail.issue.labels, detail.labels_complete) =
                    merge_followed_labels(first, followed, GH_LABEL_FOLLOW_CAP);
            }
            Ok(detail)
        })
    }

    fn create_issue<'a>(
        &'a self,
        draft: &'a IssueDraft,
    ) -> BoxFuture<'a, Result<Issue, IssueError>> {
        Box::pin(async move {
            let scope = self.resolve_scope(draft.project_id.as_deref(), true)?;
            validate_title(&draft.title)?;
            let expected_host = self.expected_host(scope.as_deref()).await?;
            let mut args = vec!["issue", "create", "--title", &draft.title];
            let body_val;
            if let Some(body) = &draft.body {
                body_val = body.clone();
                args.extend(["--body", &body_val]);
            } else {
                args.extend(["--body", ""]);
            }
            // Only the repository scope is forwarded: other configured flags
            // are list filters (`--state`, `--label`…) that `create` rejects.
            if let Some(repo) = scope.as_deref() {
                args.extend(["--repo", repo]);
            }
            // Parse the printed URL, verify it landed in the requested repo,
            // and re-fetch with that exact scope (no cwd fallback).
            let url = self.gh(&args).await?.trim().to_string();
            let (repo, number) = validated_repo_number_from_url(&url, expected_host.as_deref())?;
            if let Some(want) = scope.as_deref() {
                let tail = |r: &str| r.rsplit('/').take(2).collect::<Vec<_>>().join("/");
                if !tail(want).eq_ignore_ascii_case(&tail(&repo)) {
                    return Err(IssueError::Parse(
                        "created GitHub issue is not in the requested repository".into(),
                    ));
                }
            }
            let json = self
                .gh(&[
                    "issue",
                    "view",
                    &number,
                    "--repo",
                    &repo,
                    "--json",
                    GH_LIST_FIELDS,
                ])
                .await?;
            let gi: GhIssue =
                serde_json::from_str(&json).map_err(|e| IssueError::Parse(e.to_string()))?;
            gh_issue_to_domain_with_host(gi, expected_host.as_deref())
        })
    }

    fn update_issue<'a>(
        &'a self,
        id: &'a str,
        patch: &'a IssuePatch,
    ) -> BoxFuture<'a, Result<Issue, IssueError>> {
        Box::pin(async move {
            let (id_repo, number) = split_id(id)?;
            let scoped = self.resolve_scope(id_repo, true)?;
            let repo = scoped.as_deref();
            if let Some(title) = patch.title.as_deref() {
                validate_title(title)?;
            }
            let expected_host = self.expected_host(repo).await?;
            // Scope every mutation to the issue's own repo — without `--repo`, `gh`
            // resolves against the process cwd and can close/edit the wrong repo's
            // issue #N.
            let repo_flag: Vec<&str> = match repo {
                Some(r) => vec!["--repo", r],
                None => vec![],
            };

            // Handle status (open / close).
            let mut status_applied = false;
            if let Some(status) = patch.status {
                let sub = match status {
                    IssueStatus::Done | IssueStatus::Cancelled => "close",
                    _ => "reopen",
                };
                let mut args = vec!["issue", sub, number];
                args.extend_from_slice(&repo_flag);
                self.gh(&args).await?;
                status_applied = true;
            }

            // Handle title update.
            if let Some(title) = &patch.title {
                let mut args = vec!["issue", "edit", number, "--title", title];
                args.extend_from_slice(&repo_flag);
                if let Err(source) = self.gh(&args).await {
                    if status_applied {
                        return Err(IssueError::PartialUpdate {
                            applied: vec!["status"],
                            unapplied: vec!["title"],
                            unverified: Vec::new(),
                            source: Box::new(source),
                        });
                    }
                    return Err(source);
                }
            }

            // Re-fetch the updated issue.
            let mut args = vec!["issue", "view", number, "--json", GH_LIST_FIELDS];
            args.extend_from_slice(&repo_flag);
            let json = match self.gh(&args).await {
                Ok(json) => json,
                Err(source) if status_applied || patch.title.is_some() => {
                    return Err(IssueError::PartialUpdate {
                        applied: Vec::new(),
                        unapplied: Vec::new(),
                        unverified: requested_github_fields(patch),
                        source: Box::new(source),
                    });
                }
                Err(source) => return Err(source),
            };
            let gi: GhIssue = match serde_json::from_str(&json) {
                Ok(gi) => gi,
                Err(error) if status_applied || patch.title.is_some() => {
                    return Err(IssueError::PartialUpdate {
                        applied: Vec::new(),
                        unapplied: Vec::new(),
                        unverified: requested_github_fields(patch),
                        source: Box::new(IssueError::Parse(error.to_string())),
                    });
                }
                Err(error) => return Err(IssueError::Parse(error.to_string())),
            };
            let issue = match gh_issue_to_domain_with_host(gi, expected_host.as_deref()) {
                Ok(issue) => issue,
                Err(source) if status_applied || patch.title.is_some() => {
                    return Err(IssueError::PartialUpdate {
                        applied: Vec::new(),
                        unapplied: Vec::new(),
                        unverified: requested_github_fields(patch),
                        source: Box::new(source),
                    });
                }
                Err(source) => return Err(source),
            };
            let mut applied = Vec::new();
            let mut unverified = Vec::new();
            if let Some(status) = patch.status {
                let expected_closed = matches!(status, IssueStatus::Done | IssueStatus::Cancelled);
                if matches!(issue.status, IssueStatus::Done) == expected_closed {
                    applied.push("status");
                } else {
                    unverified.push("status");
                }
            }
            if let Some(title) = patch.title.as_deref() {
                // GitHub strips surrounding whitespace from issue titles.
                if issue.title.trim() == title.trim() {
                    applied.push("title");
                } else {
                    unverified.push("title");
                }
            }
            if !unverified.is_empty() {
                return Err(IssueError::PartialUpdate {
                    applied,
                    unapplied: Vec::new(),
                    unverified,
                    source: Box::new(IssueError::Api(
                        "GitHub did not apply the requested fields".into(),
                    )),
                });
            }
            Ok(issue)
        })
    }

    fn search<'a>(
        &'a self,
        query_str: &'a str,
        limit: usize,
    ) -> BoxFuture<'a, Result<Vec<Issue>, IssueError>> {
        Box::pin(async move {
            let scope = self.effective_repo(None)?;
            let expected_host = self.expected_host(scope.as_deref()).await?;
            let limit_str = effective_issue_limit(limit).to_string();
            let mut args: Vec<&str> = vec![
                "issue",
                "list",
                "--search",
                query_str,
                "--json",
                GH_LIST_FIELDS,
                "--limit",
                &limit_str,
            ];
            // Apply the user's extra flags (e.g. `--repo owner/repo`) so search is
            // scoped the same way list_issues is, rather than falling back to cwd.
            self.validate_extra_flags()?;
            let extra: Vec<&str> = self.extra_flags.iter().map(|s| s.as_str()).collect();
            args.extend(extra);
            let json = self.gh(&args).await?;
            let mut issues: Vec<GhIssue> =
                serde_json::from_str(&json).map_err(|e| IssueError::Parse(e.to_string()))?;
            let capped = limit == 0 && issues.len() > GH_LIST_CAP;
            if capped {
                issues.truncate(GH_LIST_CAP);
            }
            let mapped = issues
                .into_iter()
                .map(|issue| gh_issue_to_domain_with_host(issue, expected_host.as_deref()))
                .collect::<Result<Vec<_>, _>>()?;
            if capped {
                return Err(IssueError::PartialList {
                    issues: mapped,
                    reason: "GitHub issue search reached the 100-issue cap",
                });
            }
            Ok(mapped)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn detail_json_with_labels(n: usize) -> serde_json::Value {
        let labels: Vec<_> = (0..n).map(|i| json!({ "name": format!("l{i}") })).collect();
        json!({
            "number": 7,
            "title": "t",
            "state": "OPEN",
            "body": "",
            "assignees": [],
            "labels": labels,
            "url": "https://github.com/o/r/issues/7",
            "updatedAt": "1970-01-01T00:00:06Z",
            "comments": []
        })
    }

    #[test]
    fn detail_labels_complete_below_page() {
        for n in [0usize, 99] {
            let v = detail_json_with_labels(n);
            for text in [
                serde_json::to_string(&v).unwrap(),
                serde_json::to_string_pretty(&v).unwrap(),
            ] {
                let d = parse_issue_detail(&text, Some("github.com")).unwrap();
                assert!(d.labels_complete, "{n} labels");
                assert_eq!(d.issue.labels.len(), n);
            }
        }
    }

    #[test]
    fn detail_labels_incomplete_at_full_page() {
        let v = detail_json_with_labels(100);
        for text in [
            serde_json::to_string(&v).unwrap(),
            serde_json::to_string_pretty(&v).unwrap(),
        ] {
            let d = parse_issue_detail(&text, Some("github.com")).unwrap();
            assert!(!d.labels_complete);
        }
    }

    #[test]
    fn labels_need_follow_up_only_at_a_full_page() {
        assert!(!labels_need_follow_up(0));
        assert!(!labels_need_follow_up(99));
        assert!(labels_need_follow_up(100));
    }

    #[test]
    fn labels_follow_up_args_address_the_scope() {
        assert_eq!(
            labels_follow_up_args(Some("o/r"), "7"),
            [
                "api",
                "--paginate",
                "repos/o/r/issues/7/labels?per_page=100",
                "--jq",
                ".[].name"
            ]
        );
        assert_eq!(
            labels_follow_up_args(Some("ghe.example.com/o/r"), "7"),
            [
                "api",
                "--paginate",
                "--hostname",
                "ghe.example.com",
                "repos/o/r/issues/7/labels?per_page=100",
                "--jq",
                ".[].name"
            ]
        );
        assert_eq!(
            labels_follow_up_args(None, "7")[2],
            "repos/{owner}/{repo}/issues/7/labels?per_page=100"
        );
    }

    fn first_page() -> Vec<String> {
        (0..GH_LABEL_PAGE).map(|i| format!("l{i}")).collect()
    }

    #[test]
    fn merge_followed_labels_replaces_on_success() {
        let followed = (0..150).map(|i| format!("l{i}\n")).collect::<String>();
        let (labels, complete) = merge_followed_labels(first_page(), Ok(followed), 1000);
        assert!(complete);
        assert_eq!(labels.len(), 150);
        assert_eq!(labels[149], "l149");
    }

    #[test]
    fn merge_followed_labels_keeps_first_page_on_error() {
        let (labels, complete) = merge_followed_labels(
            first_page(),
            Err(IssueError::Api("gh exited 1: boom".into())),
            1000,
        );
        assert!(!complete);
        assert_eq!(labels, first_page());

        let (labels, complete) = merge_followed_labels(first_page(), Ok("\n".into()), 1000);
        assert!(!complete);
        assert_eq!(labels, first_page());
    }

    #[test]
    fn merge_followed_labels_caps_at_1000() {
        let exactly = (0..1000).map(|i| format!("l{i}\n")).collect::<String>();
        let (labels, complete) = merge_followed_labels(first_page(), Ok(exactly), 1000);
        assert!(complete);
        assert_eq!(labels.len(), 1000);

        let over = (0..1001).map(|i| format!("l{i}\n")).collect::<String>();
        let (labels, complete) = merge_followed_labels(first_page(), Ok(over), 1000);
        assert!(!complete);
        assert_eq!(labels.len(), 1000);
        assert_eq!(labels[999], "l999");
    }

    #[test]
    fn merge_followed_labels_parses_a_blank_trailing_line() {
        // gh --jq output: one name per line, ending in a newline and here a
        // blank line too; CRLF endings and names with spaces survive intact.
        let followed = "bug\ngood first issue\r\nui\n\n";
        let (labels, complete) = merge_followed_labels(first_page(), Ok(followed.into()), 1000);
        assert!(complete);
        assert_eq!(labels, ["bug", "good first issue", "ui"]);
    }

    #[test]
    fn parse_ms_valid_and_invalid() {
        assert_eq!(parse_ms(Some("1970-01-01T00:00:05Z")), 5000);
        assert_eq!(parse_ms(Some("nope")), 0);
        assert_eq!(parse_ms(None), 0);
    }

    #[test]
    fn issue_to_domain_open_maps_to_todo() {
        let gi: GhIssue = serde_json::from_value(json!({
            "number": 42,
            "title": "Open bug",
            "state": "OPEN",
            "body": "steps to repro",
            "assignees": [{ "login": "octocat" }],
            "labels": [{ "name": "bug" }, { "name": "p2" }],
            "url": "https://github.com/o/r/issues/42",
            "updatedAt": "1970-01-01T00:00:06Z"
        }))
        .unwrap();
        let issue = gh_issue_to_domain_with_host(gi, Some("github.com")).unwrap();
        // The id now carries owner/repo so mutations can pass `--repo`.
        assert_eq!(issue.id, "github:o/r#42");
        assert_eq!(issue.number, "42");
        assert_eq!(issue.provider, "github");
        assert_eq!(issue.title, "Open bug");
        assert_eq!(issue.body.as_deref(), Some("steps to repro"));
        assert_eq!(issue.status, IssueStatus::Todo);
        assert_eq!(issue.priority, IssuePriority::None);
        assert_eq!(issue.assignees, vec!["octocat".to_string()]);
        assert_eq!(issue.labels, vec!["bug".to_string(), "p2".to_string()]);
        assert_eq!(issue.updated_at_ms, 6000);
    }

    #[test]
    fn repo_from_url_extracts_owner_repo() {
        assert_eq!(
            repo_from_url_with_host("https://github.com/o/r/issues/42", Some("github.com"))
                .as_deref(),
            Some("o/r")
        );
        assert_eq!(
            repo_from_url_with_host(
                "https://github.com/my-org/my.repo/issues/1",
                Some("github.com")
            )
            .as_deref(),
            Some("my-org/my.repo")
        );
        // A configured enterprise host is retained in the scoped repository
        // identity so later `gh --repo` calls preserve the authority.
        assert_eq!(
            repo_from_url_with_host("https://example.com/o/r/issues/1", Some("github.com")),
            None
        );
        assert_eq!(
            repo_from_url_with_host("not a url", Some("github.com")),
            None
        );
        assert_eq!(
            repo_from_url_with_host("https://github.com/o", Some("github.com")),
            None
        );
        assert_eq!(
            repo_from_url_with_host("https://github.com:443/o/r/issues/1", Some("github.com")),
            Some("o/r".into())
        );
        assert_eq!(
            repo_from_url_with_host("https://github.com:8443/o/r/issues/1", Some("github.com")),
            None
        );
        assert_eq!(
            repo_from_url_with_host(
                "https://github.com/o/r/issues/1?x=1#comment",
                Some("github.com")
            ),
            Some("o/r".into())
        );
        assert_eq!(
            repo_from_url_with_host("https://github.com/o/r/tree/1", Some("github.com")),
            None
        );
        assert_eq!(
            repo_from_url_with_host("https://ghe.example/o/r/issues/1", Some("ghe.example")),
            Some("ghe.example/o/r".into())
        );
        assert_eq!(
            repo_from_url_with_host("https://ghe.example/o//r/issues/1", Some("ghe.example")),
            None
        );
    }

    #[test]
    fn explicit_enterprise_scope_admits_response_without_ambient_gh_host() {
        let backend = GitHubIssuesBackend::new(vec!["--repo".into(), "ghe.example/o/r".into()]);
        assert_eq!(
            backend.effective_host(None).unwrap().as_deref(),
            Some("ghe.example")
        );
        let unconfigured = GitHubIssuesBackend::new(Vec::new());
        assert_eq!(
            unconfigured
                .effective_host(Some("ghe.example/o/r"))
                .unwrap(),
            Some("ghe.example".into())
        );
        assert_eq!(
            unconfigured.host_for_repo(Some("ghe.example/o/r")).unwrap(),
            Some("ghe.example".into())
        );
        let gi: GhIssue = serde_json::from_value(json!({
            "number": 7,
            "title": "enterprise",
            "state": "OPEN",
            "url": "https://ghe.example/o/r/issues/7?view=full#top"
        }))
        .unwrap();
        let issue = gh_issue_to_domain_with_host(gi, Some("ghe.example")).unwrap();
        assert_eq!(issue.id, "github:ghe.example/o/r#7");
        let wrong: GhIssue = serde_json::from_value(json!({
            "number": 7,
            "title": "wrong host",
            "state": "OPEN",
            "url": "https://github.com/o/r/issues/7"
        }))
        .unwrap();
        assert!(gh_issue_to_domain_with_host(wrong, Some("ghe.example")).is_err());
    }

    #[test]
    fn extra_repo_flag_forms_are_checked() {
        let mut backend = GitHubIssuesBackend::new(vec!["-R".into(), "o/r".into()]);
        assert!(backend.validate_extra_flags().is_ok());
        backend.extra_flags = vec!["--repo=o/r".into()];
        assert!(backend.validate_extra_flags().is_ok());
        backend.extra_flags = vec!["--repo".into(), "ghe.example/o/.github".into()];
        assert!(backend.validate_extra_flags().is_ok());
        backend.extra_flags = vec!["-R=../r".into()];
        assert!(backend.validate_extra_flags().is_err());
    }

    #[test]
    fn split_id_round_trips_scoped_and_bare_ids() {
        // Scoped id: repo is recovered for `--repo`, number is bare.
        assert_eq!(split_id("github:o/r#42").unwrap(), (Some("o/r"), "42"));
        // Legacy bare ids (with or without prefix) carry no repo.
        assert_eq!(split_id("github:42").unwrap(), (None, "42"));
        assert_eq!(split_id("42").unwrap(), (None, "42"));
        // An id built from a real issue round-trips through split_id.
        let gi: GhIssue = serde_json::from_value(json!({
            "number": 99,
            "title": "t",
            "state": "OPEN",
            "url": "https://github.com/acme/widgets/issues/99"
        }))
        .unwrap();
        let id = gh_issue_to_domain_with_host(gi, Some("github.com"))
            .unwrap()
            .id;
        assert_eq!(id, "github:acme/widgets#99");
        assert_eq!(split_id(&id).unwrap(), (Some("acme/widgets"), "99"));
        assert!(split_id("github:acme/widgets#0").is_err());
        assert!(split_id("github:acme/widgets#42#43").is_err());
    }

    #[test]
    fn malformed_response_url_does_not_downgrade_to_bare_id() {
        let gi: GhIssue = serde_json::from_value(json!({
            "number": 42,
            "title": "bad authority",
            "state": "OPEN",
            "url": "https://github.com.attacker/o/r/issues/42"
        }))
        .unwrap();
        assert!(gh_issue_to_domain_with_host(gi, Some("github.com")).is_err());
    }

    #[test]
    fn issue_to_domain_closed_maps_to_done() {
        let gi: GhIssue = serde_json::from_value(json!({
            "number": 7,
            "title": "Closed",
            "state": "CLOSED",
            "url": "https://github.com/o/r/issues/7"
        }))
        .unwrap();
        let issue = gh_issue_to_domain_with_host(gi, Some("github.com")).unwrap();
        assert_eq!(issue.status, IssueStatus::Done);
        assert_eq!(issue.body, None);
        assert!(issue.assignees.is_empty());
        assert!(issue.labels.is_empty());
        assert_eq!(issue.updated_at_ms, 0, "missing updatedAt ⇒ 0");
    }

    #[test]
    fn remote_url_host_handles_git_url_forms() {
        assert_eq!(
            remote_url_host("https://ghe.example/o/r.git"),
            Some(("ghe.example".into(), false))
        );
        assert_eq!(
            remote_url_host("ssh://git@ghe.example:2222/o/r.git"),
            Some(("ghe.example".into(), true))
        );
        assert_eq!(
            remote_url_host("git@ghe.example:o/r.git"),
            Some(("ghe.example".into(), true))
        );
        assert_eq!(
            remote_url_host("github-work:o/r"),
            Some(("github-work".into(), true))
        );
        assert_eq!(remote_url_host("/srv/git/r.git"), None);
        assert_eq!(remote_url_host("./rel/path:odd"), None);
        assert_eq!(remote_url_host("file:///srv/git/r.git"), None);
    }

    #[test]
    fn pick_gh_remote_follows_gh_remote_priority() {
        let remotes = "fork https://ghe.example/me/r.git (fetch)\n\
                       origin https://ghe.example/o/r.git (fetch)\n\
                       upstream https://up.example/o/r.git (fetch)\n";
        assert_eq!(
            pick_gh_remote_candidates(remotes, ""),
            vec![
                "https://up.example/o/r.git".to_owned(),
                "https://ghe.example/o/r.git".to_owned(),
                "https://ghe.example/me/r.git".to_owned(),
            ]
        );
        let resolved = "remote.fork.gh-resolved base\n";
        assert_eq!(
            pick_gh_remote_candidates(remotes, resolved),
            vec![
                "https://ghe.example/me/r.git".to_owned(),
                "https://up.example/o/r.git".to_owned(),
                "https://ghe.example/o/r.git".to_owned(),
            ]
        );
        assert_eq!(
            pick_gh_remote_candidates("a.b git@ghe.example:o/r.git (fetch)\n", ""),
            vec!["git@ghe.example:o/r.git".to_owned()],
            "remote names may contain dots"
        );
        assert!(pick_gh_remote_candidates("", "").is_empty());
    }

    #[test]
    fn normalize_remote_host_keeps_github_com_on_the_default_path() {
        assert_eq!(normalize_remote_host("github.com"), None);
        assert_eq!(normalize_remote_host("SSH.GitHub.com"), None);
        assert_eq!(
            normalize_remote_host("GHE.Example"),
            Some("ghe.example".into())
        );
        assert_eq!(normalize_remote_host("bad_host"), None);
    }

    /// Regression (THE-3438): `create_issue` applies the same local title
    /// check as `update_issue` instead of handing a blank or multi-line title
    /// to `gh issue create --title`.
    #[tokio::test]
    async fn invalid_create_title_is_rejected_before_spawning_gh() {
        let dir = tempfile::tempdir().unwrap();
        let mut backend = GitHubIssuesBackend::new(vec!["--repo".into(), "o/r".into()]);
        backend.program = Some(dir.path().join("missing-gh").into_os_string());
        for title in ["", " \t ", "two\nlines"] {
            let error = backend
                .create_issue(&IssueDraft {
                    title: title.into(),
                    ..Default::default()
                })
                .await
                .unwrap_err();
            assert!(
                matches!(
                    error,
                    IssueError::Policy("issue title must be non-empty single-line text")
                ),
                "{title:?}: {error:?}"
            );
        }
    }

    #[tokio::test]
    async fn invalid_title_is_rejected_before_spawning_gh() {
        let dir = tempfile::tempdir().unwrap();
        let mut backend = GitHubIssuesBackend::new(vec!["--repo".into(), "o/r".into()]);
        backend.program = Some(dir.path().join("missing-gh").into_os_string());
        for title in ["", " \t ", "two\nlines"] {
            let error = backend
                .update_issue(
                    "github:o/r#7",
                    &IssuePatch {
                        title: Some(title.into()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap_err();
            assert!(matches!(
                error,
                IssueError::Policy("issue title must be non-empty single-line text")
            ));
        }
    }
}

#[cfg(all(test, unix))]
mod fake_gh_tests;
