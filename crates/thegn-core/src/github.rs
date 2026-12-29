//! GitHub via the `gh` CLI — the **transport** half of the GitHub forge.
//!
//! This module is the one place in the workspace that runs `gh`; it is the
//! `GithubCli` implementation of [`crate::forge::Forge`] and nothing else may
//! name it (the `forge-leak` ratchet in `just lint` pins that). Models and
//! parsers live in [`crate::forge::model`]; the trait and its error type in
//! [`crate::forge`].
//!
//! Everything runs with `cwd = worktree` (locally, or over ssh on the remote
//! host) so `gh` auto-detects the repo from its remote.

pub use crate::forge::ForgeError as GhError;
use crate::forge::checkout::{ForgeCheckoutScope, checkout_scope, checkout_scope_for_branch};
use crate::forge::model::*;
use crate::remote::GitLoc;
use serde::Deserialize;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

const WHOAMI_TIMEOUT: Duration = Duration::from_secs(3);
const GH_PROBE_OUTPUT_CAP: usize = 4096;
const GH_READ_TIMEOUT: Duration = Duration::from_secs(30);
const GH_READ_OUTPUT_CAP: usize = 16 * 1024 * 1024;
const GH_DIFF_TIMEOUT: Duration = Duration::from_secs(60);
const GH_DIFF_OUTPUT_CAP: usize = 64 * 1024 * 1024;
const GH_MUTATION_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const GH_MUTATION_OUTPUT_CAP: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GhDeadlineRule {
    command: &'static [&'static str],
    deadline: Duration,
    cap: usize,
}

#[cfg(test)]
mod review_window_tests {
    use super::{CONVERSATION_QUERY, parse_conversation};
    use crate::agent_task::{TaskKind, default_prompt};
    use crate::issue::AgentDispatchStatus;
    use crate::pr_review_tasks::{ExistingReviewTask, PrReviewTaskContext, reconcile_review_tasks};
    use crate::review::PrReviewSnapshot;

    #[test]
    fn conversation_query_window_revises_task_prompt_for_the_newest_comment() {
        assert!(CONVERSATION_QUERY.contains("comments(last:64)"));
        assert!(CONVERSATION_QUERY.contains("nodes{id author{login} body createdAt diffHunk}"));

        let make_response = |last_body: &str| {
            let comments = (2..=65)
                .map(|index| {
                    serde_json::json!({
                        "id": format!("COMMENT_{index}"),
                        "author": {"login": "reviewer"},
                        "body": if index == 65 { last_body } else { "older feedback" },
                        "createdAt": "2026-12-13T12:00:00Z",
                        "diffHunk": "@@ -1 +1 @@"
                    })
                })
                .collect::<Vec<_>>();
            serde_json::json!({"reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[{
                "id":"THREAD_1","isResolved":false,"path":"src/lib.rs","line":42,
                "comments":{"nodes":comments}
            }]}})
        };
        let make_snapshot = |body: &str| PrReviewSnapshot {
            pr_number: 22,
            head_oid: "HEAD_1".into(),
            conversation: parse_conversation(&make_response(body)),
            ..Default::default()
        };
        let context = PrReviewTaskContext {
            forge: "github",
            repository: "acme/widget",
            pr_url: "https://github.com/acme/widget/pull/22",
            pr_title: "Review feedback",
            base: "main",
            worktree_path: "/wt/feature",
            role: "coder",
            prompt_template: default_prompt(TaskKind::PrReview),
        };
        let before = reconcile_review_tasks(&make_snapshot("old tail"), context, &[]).unwrap();
        let prior = ExistingReviewTask {
            id: 7,
            issue_id: before.upserts[0].issue_id.clone(),
            source_key: before.upserts[0].source_key.clone(),
            source_revision: before.upserts[0].source_revision.clone(),
            content_revision: before.upserts[0].content_revision.clone(),
            pending_source_revision: None,
            pending_content_revision: None,
            status: AgentDispatchStatus::Queued,
        };
        let after =
            reconcile_review_tasks(&make_snapshot("edited comment 65"), context, &[prior]).unwrap();
        assert_eq!(after.upserts[0].existing_id, Some(7));
        assert_ne!(
            before.upserts[0].source_revision,
            after.upserts[0].source_revision
        );
        assert!(after.upserts[0].prompt.contains("edited comment 65"));
    }
}

const GH_DEADLINE_TABLE: &[GhDeadlineRule] = &[
    GhDeadlineRule {
        command: &["pr", "diff"],
        deadline: GH_DIFF_TIMEOUT,
        cap: GH_DIFF_OUTPUT_CAP,
    },
    GhDeadlineRule {
        command: &["pr", "list"],
        deadline: GH_READ_TIMEOUT,
        cap: GH_READ_OUTPUT_CAP,
    },
    GhDeadlineRule {
        command: &["pr", "view"],
        deadline: GH_READ_TIMEOUT,
        cap: GH_READ_OUTPUT_CAP,
    },
    GhDeadlineRule {
        command: &["pr", "status"],
        deadline: GH_READ_TIMEOUT,
        cap: GH_READ_OUTPUT_CAP,
    },
    GhDeadlineRule {
        command: &["pr", "checks"],
        deadline: GH_READ_TIMEOUT,
        cap: GH_READ_OUTPUT_CAP,
    },
    GhDeadlineRule {
        command: &["run", "list"],
        deadline: GH_READ_TIMEOUT,
        cap: GH_READ_OUTPUT_CAP,
    },
    GhDeadlineRule {
        command: &["run", "view"],
        deadline: GH_READ_TIMEOUT,
        cap: GH_READ_OUTPUT_CAP,
    },
    // Issue writes before the `issue` read catch-all: a 30s read deadline
    // would kill a slow create/comment that GitHub may still apply, reporting
    // a failure the user retries into a duplicate.
    GhDeadlineRule {
        command: &["issue", "create"],
        deadline: GH_MUTATION_TIMEOUT,
        cap: GH_MUTATION_OUTPUT_CAP,
    },
    GhDeadlineRule {
        command: &["issue", "comment"],
        deadline: GH_MUTATION_TIMEOUT,
        cap: GH_MUTATION_OUTPUT_CAP,
    },
    GhDeadlineRule {
        command: &["issue"],
        deadline: GH_READ_TIMEOUT,
        cap: GH_READ_OUTPUT_CAP,
    },
    GhDeadlineRule {
        command: &["pr", "merge"],
        deadline: GH_MUTATION_TIMEOUT,
        cap: GH_MUTATION_OUTPUT_CAP,
    },
    GhDeadlineRule {
        command: &["pr", "create"],
        deadline: GH_MUTATION_TIMEOUT,
        cap: GH_MUTATION_OUTPUT_CAP,
    },
    GhDeadlineRule {
        command: &["pr", "close"],
        deadline: GH_MUTATION_TIMEOUT,
        cap: GH_MUTATION_OUTPUT_CAP,
    },
    GhDeadlineRule {
        command: &["pr", "reopen"],
        deadline: GH_MUTATION_TIMEOUT,
        cap: GH_MUTATION_OUTPUT_CAP,
    },
    GhDeadlineRule {
        command: &["pr", "ready"],
        deadline: GH_MUTATION_TIMEOUT,
        cap: GH_MUTATION_OUTPUT_CAP,
    },
    GhDeadlineRule {
        command: &["pr", "edit"],
        deadline: GH_MUTATION_TIMEOUT,
        cap: GH_MUTATION_OUTPUT_CAP,
    },
    GhDeadlineRule {
        command: &["pr", "review"],
        deadline: GH_MUTATION_TIMEOUT,
        cap: GH_MUTATION_OUTPUT_CAP,
    },
    GhDeadlineRule {
        command: &["pr", "comment"],
        deadline: GH_MUTATION_TIMEOUT,
        cap: GH_MUTATION_OUTPUT_CAP,
    },
    GhDeadlineRule {
        command: &["run", "rerun"],
        deadline: GH_MUTATION_TIMEOUT,
        cap: GH_MUTATION_OUTPUT_CAP,
    },
    GhDeadlineRule {
        command: &["workflow", "run"],
        deadline: GH_MUTATION_TIMEOUT,
        cap: GH_MUTATION_OUTPUT_CAP,
    },
];

fn deadline_for(args: &[&str]) -> (Duration, usize) {
    if args.first() == Some(&"api") {
        if args.get(1) == Some(&"graphql") {
            let field_flags = ["-f", "-F", "--field", "--raw-field"];
            let mut index = 2;
            while index < args.len() {
                let arg = args[index];
                let field_value = if field_flags.contains(&arg) {
                    args.get(index + 1).copied()
                } else {
                    ["-f=", "-F=", "--field=", "--raw-field="]
                        .iter()
                        .find_map(|prefix| arg.strip_prefix(prefix))
                };
                if let Some(document) = field_value.and_then(|value| value.strip_prefix("query=")) {
                    return if document.trim_start().starts_with("mutation") {
                        (GH_MUTATION_TIMEOUT, GH_MUTATION_OUTPUT_CAP)
                    } else {
                        (GH_READ_TIMEOUT, GH_READ_OUTPUT_CAP)
                    };
                }
                index += if field_flags.contains(&arg) { 2 } else { 1 };
            }
        }
        let mut index = 1;
        while index < args.len() {
            let arg = args[index];
            if matches!(arg, "-f" | "-F") || arg.starts_with("-f=") || arg.starts_with("-F=") {
                return (GH_MUTATION_TIMEOUT, GH_MUTATION_OUTPUT_CAP);
            }
            if matches!(arg, "-X" | "--method") {
                let method = args.get(index + 1).copied().unwrap_or_default();
                if !method.eq_ignore_ascii_case("GET") {
                    return (GH_MUTATION_TIMEOUT, GH_MUTATION_OUTPUT_CAP);
                }
                index += 2;
                continue;
            }
            if let Some(method) = arg.strip_prefix("-X")
                && !method.is_empty()
                && !method.eq_ignore_ascii_case("GET")
            {
                return (GH_MUTATION_TIMEOUT, GH_MUTATION_OUTPUT_CAP);
            }
            if let Some(method) = arg.strip_prefix("--method=")
                && !method.eq_ignore_ascii_case("GET")
            {
                return (GH_MUTATION_TIMEOUT, GH_MUTATION_OUTPUT_CAP);
            }
            index += 1;
        }
    }
    GH_DEADLINE_TABLE
        .iter()
        .find(|rule| args.starts_with(rule.command))
        .map_or((GH_READ_TIMEOUT, GH_READ_OUTPUT_CAP), |rule| {
            (rule.deadline, rule.cap)
        })
}

/// Run `gh <args>` with `cwd = worktree` (local, or over ssh on the remote host);
/// trimmed stdout on success, else a classified error.
pub fn gh_out(loc: &GitLoc, args: &[&str]) -> Result<String, GhError> {
    let (deadline, cap) = deadline_for(args);
    gh_bounded(loc, args, deadline, cap)
}

/// Run `gh <args>` with a deadline and bounded stdout/stderr capture.
fn gh_bounded(
    loc: &GitLoc,
    args: &[&str],
    deadline: Duration,
    cap: usize,
) -> Result<String, GhError> {
    let mut command = loc.gh_command(args);
    let limits = thegn_proc::Limits {
        stdout: thegn_proc::Stream::HeadOrFail { cap },
        stderr: thegn_proc::Stream::HeadOrFail { cap },
        ..thegn_proc::Limits::silent(deadline)
    };
    let run = thegn_proc::run(&mut command, &limits, &AtomicBool::new(false));
    match run.end {
        thegn_proc::End::Spawn(error) => Err(match loc {
            // A missing cwd also fails the spawn with ENOENT; that is a
            // vanished worktree, not an absent `gh`.
            GitLoc::Local(path)
                if error.kind() == std::io::ErrorKind::NotFound && !path.is_dir() =>
            {
                GhError::Other(format!("worktree directory is missing: {}", path.display()))
            }
            _ => spawn_err(error),
        }),
        thegn_proc::End::TimedOut => Err(GhError::Other(format!(
            "gh {} timed out after {}s",
            args.first().copied().unwrap_or("command"),
            deadline.as_secs_f64()
        ))),
        thegn_proc::End::LeaderExited => match run.leader {
            thegn_proc::Leader::Reaped(status)
                if status.success()
                    && run.group == thegn_proc::GroupState::Drained
                    && run.stdout.eof
                    && run.stderr.eof =>
            {
                Ok(trimmed_stdout(run.stdout.bytes))
            }
            thegn_proc::Leader::Reaped(status) if status.success() => Err(GhError::Other(
                "gh exited but a child process kept running or held its output open".into(),
            )),
            thegn_proc::Leader::Reaped(status) => {
                let stderr = String::from_utf8_lossy(&run.stderr.bytes).to_lowercase();
                if stderr.trim().is_empty() {
                    // A silent failure (killed, or an exit with no message)
                    // must still say what failed rather than an empty error.
                    Err(GhError::Other(format!(
                        "gh {} failed with no error output ({status})",
                        args.first().copied().unwrap_or("command")
                    )))
                } else {
                    Err(classify(&stderr))
                }
            }
            leader => Err(GhError::Other(format!(
                "gh exited but its leader was not reaped: {leader:?}"
            ))),
        },
        thegn_proc::End::Cancelled => Err(GhError::Other("gh was cancelled".into())),
        thegn_proc::End::OutputLimit(which) => Err(GhError::Other(format!(
            "gh {} exceeded its output bound ({which:?})",
            args.first().copied().unwrap_or("command")
        ))),
        thegn_proc::End::Supervise(error) => Err(GhError::Other(format!(
            "gh {} could not be supervised: {error}",
            args.first().copied().unwrap_or("command")
        ))),
    }
}

/// `gh` stdout as trimmed text, reusing the captured buffer. A read may
/// return up to `GH_DIFF_OUTPUT_CAP` bytes (a large `gh pr diff`), so the
/// valid-UTF-8 case trims in place instead of copying the whole capture again.
fn trimmed_stdout(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(mut text) => {
            let end = text.trim_end().len();
            text.truncate(end);
            let start = text.len() - text.trim_start().len();
            text.drain(..start);
            text
        }
        Err(error) => String::from_utf8_lossy(error.as_bytes()).trim().to_string(),
    }
}

#[cfg(test)]
mod trimmed_stdout_tests {
    use super::trimmed_stdout;

    #[test]
    fn trimmed_stdout_matches_lossy_trim_for_every_shape() {
        let cases: [&[u8]; 7] = [
            b"",
            b"  \n\t ",
            b"plain",
            b"\n  diff --git a/x b/x\n+line\n\n",
            "\u{a0}caf\u{e9}\u{2003}\n".as_bytes(),
            b"\xffbad utf8\n",
            b"  ok \xc3\n",
        ];
        for bytes in cases {
            assert_eq!(
                trimmed_stdout(bytes.to_vec()),
                String::from_utf8_lossy(bytes).trim(),
                "{bytes:?}"
            );
        }
    }

    #[test]
    fn trimmed_stdout_reuses_the_capture_buffer_for_valid_utf8() {
        // A 64 MiB diff capture must not be copied a second time: the
        // returned text owns the very allocation gh's stdout was read into.
        let mut bytes = Vec::with_capacity(4096);
        bytes.extend_from_slice(b"\n  diff --git a/x b/x\n+line\n\n");
        let buffer = bytes.as_ptr();
        let text = trimmed_stdout(bytes);
        assert_eq!(text, "diff --git a/x b/x\n+line");
        assert_eq!(text.as_ptr(), buffer);
        assert_eq!(text.capacity(), 4096);
    }
}

fn whoami_with_timeout(loc: &GitLoc, timeout: Duration) -> Result<String, GhError> {
    gh_bounded(
        loc,
        &["api", "user", "--jq", ".login"],
        timeout,
        GH_PROBE_OUTPUT_CAP,
    )
}

/// `gh api <rest>`, pinned to the selected GitHub forge's origin host.
///
/// Unlike `gh pr …`, `gh api` never reads the worktree's remote: without
/// `--hostname` it targets `GH_HOST` or github.com, so an enterprise
/// worktree's reads would miss and its writes could land on a same-named
/// github.com repository. The default forge accepts only github.com; an
/// Enterprise forge accepts only a recognized non-public origin. Always
/// passing the hostname prevents ambient GH_HOST from changing the target.
fn api_args(loc: &GitLoc, rest: &[&str], enterprise: bool) -> Result<Vec<String>, GhError> {
    let identity = origin_identity(loc)?;
    let public = identity.host.eq_ignore_ascii_case("github.com");
    if public == enterprise {
        return Err(GhError::NotConfigured(
            "origin authority does not match the selected GitHub forge".into(),
        ));
    }
    let mut args = vec!["api".to_owned()];
    if rest.first() == Some(&"graphql") {
        args.push("graphql".to_owned());
        args.extend(["--hostname".to_owned(), identity.host]);
        args.extend(rest[1..].iter().map(|arg| (*arg).to_owned()));
        return Ok(args);
    }
    args.extend(["--hostname".to_owned(), identity.host]);
    args.extend(rest.iter().map(|arg| (*arg).to_owned()));
    Ok(args)
}

/// `gh_out` for an `api` call built by `api_args`.
fn gh_api_out(loc: &GitLoc, rest: &[&str], enterprise: bool) -> Result<String, GhError> {
    let args = api_args(loc, rest, enterprise)?;
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    gh_out(loc, &argv)
}

/// Run `gh <args>` for its exit code (output discarded). Errors classified.
pub fn gh_run(loc: &GitLoc, args: &[&str]) -> Result<(), GhError> {
    let (deadline, cap) = deadline_for(args);
    gh_bounded(loc, args, deadline, cap).map(|_| ())
}

/// Map a spawn failure (e.g. `gh` binary absent) onto the right `GhError`.
/// On a local worktree `gh_command` spawns `gh` directly, so a missing binary
/// surfaces here as `ErrorKind::NotFound` rather than through `classify`.
pub(crate) fn spawn_err(e: std::io::Error) -> GhError {
    if e.kind() == std::io::ErrorKind::NotFound {
        GhError::NotInstalled
    } else {
        GhError::Other(e.to_string())
    }
}

/// `stderr` with same-line quoted spans (`'org/repo'`, `"branch"`,
/// `"https://…"`) emptied, so words inside a repository, branch or URL name
/// cannot select an error class. A quote right after a letter or digit is an
/// apostrophe (`can't`), not a span opener, and an unclosed quote is kept.
/// Backslashes escape the next character inside a double-quoted span.
fn without_quoted_spans(stderr: &str) -> String {
    let mut out = String::with_capacity(stderr.len());
    let mut rest = stderr;
    let mut prev: Option<char> = None;
    let mut unclosed_single = false;
    let mut unclosed_double = false;
    while let Some(c) = rest.chars().next() {
        let after = &rest[c.len_utf8()..];
        if c == '\n' {
            out.push(c);
            prev = Some(c);
            unclosed_single = false;
            unclosed_double = false;
            rest = after;
            continue;
        }
        if matches!(c, '\'' | '"') && !prev.is_some_and(char::is_alphanumeric) {
            let already_unclosed = if c == '"' {
                unclosed_double
            } else {
                unclosed_single
            };
            if !already_unclosed {
                if let Some(end) = quoted_span_end(after, c) {
                    out.push(c);
                    out.push(c);
                    prev = Some(c);
                    rest = &after[end..];
                    continue;
                }
                if c == '"' {
                    unclosed_double = true;
                } else {
                    unclosed_single = true;
                }
            }
        }
        out.push(c);
        prev = Some(c);
        rest = after;
    }
    out
}

/// Byte offset just past the closing `quote` in `after`, or `None` when the
/// span is unclosed on its line. A backslash escapes the next character inside
/// a double-quoted span.
fn quoted_span_end(after: &str, quote: char) -> Option<usize> {
    let mut chars = after.char_indices();
    while let Some((index, ch)) = chars.next() {
        if ch == '\n' {
            return None;
        }
        if ch == '\\' && quote == '"' {
            match chars.next() {
                Some((_, '\n')) | None => return None,
                Some(_) => continue,
            }
        }
        if ch == quote {
            return Some(index + ch.len_utf8());
        }
    }
    None
}

/// Whether `stderr` contains an explicit HTTP 5xx server-error status.
fn has_http_5xx(stderr: &str) -> bool {
    stderr.match_indices("http 5").any(|(index, _)| {
        stderr
            .as_bytes()
            .get(index + 6..index + 8)
            .is_some_and(|digits| digits.iter().all(u8::is_ascii_digit))
    })
}

pub(crate) fn classify(stderr: &str) -> GhError {
    let original = stderr;
    let unquoted = without_quoted_spans(stderr);
    let stderr = unquoted.as_str();
    // Shell-shaped "not found" only — a bare "not found" also matches gh's REST
    // `Not Found (HTTP 404)`, so the NotInstalled patterns must be specific.
    // A remote `cd <worktree> && gh …` whose `cd` failed (bash: "cd: <path>: no
    // such file or directory", dash: "cd: can't cd to <path>") never ran gh:
    // the worktree is gone, so report the shell's message rather than
    // NotInstalled.
    if stderr.lines().any(|line| {
        (line.starts_with("bash:") || line.starts_with("sh:") || line.starts_with("dash:"))
            && line.contains(": cd: ")
    }) {
        GhError::Other(original.trim().to_string())
    } else if stderr.contains("command not found")
        || stderr.contains("no such file or directory")
        // A shell's "gh: not found" means the binary is missing — but gh's own
        // REST error "Not Found (HTTP 404)" also contains ": not found", so only
        // treat the bare form (no HTTP status) as NotInstalled.
        || (stderr.contains(": not found") && !stderr.contains("http"))
    {
        GhError::NotInstalled
    } else if stderr.contains("no pull requests found")
        || stderr.contains("no default remote repository")
        || stderr.contains("no open pull request")
        || stderr.contains("no pr ")
        || stderr.contains("http 404")
        || stderr.contains("not found (http")
    {
        // A 404 against a PR/repo endpoint means the target is gone, not that
        // gh is missing — fold it into the "no PR" state rather than Other.
        GhError::NoPr
    } else if stderr.contains("not logged")
        || stderr.contains("authentication")
        || stderr.contains("gh auth login")
        || stderr.contains("http 401")
    {
        GhError::NotAuthenticated
    } else if stderr.contains("rate limit") || stderr.contains("api rate") {
        GhError::RateLimited
    } else if has_http_5xx(stderr) {
        // An explicit HTTP server error is an answer from GitHub, not a
        // transport failure; keep it Other even when the body mentions a
        // timeout or reset.
        GhError::Other(original.trim().to_string())
    } else if stderr.contains("error connecting to")
        || stderr.contains("could not resolve host")
        || stderr.contains("no such host")
        || stderr.contains("connection refused")
        || stderr.contains("network is unreachable")
        || stderr.contains("i/o timeout")
        || stderr.contains("check your internet connection")
        || stderr.contains("tls handshake")
        || stderr.contains("no route to host")
        || stderr.contains("host is down")
        || stderr.contains("connection timed out")
        || stderr.contains("operation timed out")
        || stderr.contains("connection reset by peer")
    {
        // Transient network failure — distinct from Other so the UI can show
        // "GitHub unreachable" and callers can circuit-break.
        GhError::Offline
    } else {
        GhError::Other(original.trim().to_string())
    }
}

const PR_FIELDS: &str = "number,title,state,url,author,isDraft,headRefName,headRefOid,baseRefName,\
                         mergeable,mergeStateStatus,reviewDecision,statusCheckRollup";

/// Fetch the PR state for a worktree, mapping every failure mode to a PanelState.
pub fn pr_status(loc: &GitLoc) -> PrPanel {
    pr_status_of(loc, None)
}

/// As [`pr_status`], but for an explicitly named pull request.
///
/// The PR queue tracks entries by number — including ones with no local
/// checkout — so it cannot rely on `gh` inferring the PR from the current
/// branch. Shares the error mapping so both paths report failures identically.
pub fn pr_status_for(loc: &GitLoc, number: u64) -> PrPanel {
    pr_status_of(loc, Some(number))
}

fn pr_status_of(loc: &GitLoc, number: Option<u64>) -> PrPanel {
    let branch = match loc.git_text(&["rev-parse", "--abbrev-ref", "HEAD"]) {
        Ok(branch) => branch,
        Err(error) => {
            tracing::debug!(
                target: "thegn::github",
                path = %loc.path(),
                %error,
                "could not read branch for pull-request panel"
            );
            String::new()
        }
    };
    PrPanel::from_result(pr_status_raw(loc, number), loc.path(), branch)
}

/// `gh pr view [<n>] --json …` as a `Result` — the forge-trait shape.
pub fn pr_status_raw(loc: &GitLoc, number: Option<u64>) -> Result<PrStatus, GhError> {
    // Name the PR explicitly. A bare `gh pr view` resolves it through the
    // branch's push/upstream config, which can land on ANOTHER branch's PR
    // (e.g. a worktree branch auto-tracking `origin/main`).
    let (selector, scope) = match number {
        // The PR queue can ask about a number from a location with no
        // checked-out branch. Keep that established path rooted at origin;
        // branch-scoped calls below carry the complete captured scope.
        Some(n) => (n.to_string(), Some(gh_repo_scope_origin(loc)?)),
        None => {
            let checkout = checkout_scope(loc)?;
            let number = branch_pr_number(loc, &checkout)?;
            (number.to_string(), Some(scope_for_checkout(&checkout)?))
        }
    };
    let mut args: Vec<String> = vec!["pr".into(), "view".into(), selector];
    if let Some(scope) = &scope {
        args.extend(["--repo".into(), scope.clone()]);
    }
    args.extend(["--json".into(), PR_FIELDS.into()]);
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    let json = gh_out(loc, &argv)?;
    serde_json::from_str::<PrStatus>(&json).map_err(|e| GhError::Other(format!("parse error: {e}")))
}

/// As [`pr_status`], plus best-effort review threads + open issues — the
/// background cache-refresh feed. Extra fetches never fail the panel: any
/// error just leaves the corresponding list empty.
pub fn pr_status_full(loc: &GitLoc) -> PrPanel {
    let mut panel = pr_status(loc);
    if let PanelState::Pr(pr) = &panel.state
        && let Some((owner, repo)) = owner_repo_from_url(&pr.url)
    {
        panel.threads = review_threads(loc, &owner, &repo, pr.number).unwrap_or_default();
    }
    panel.issues = issue_list(loc, 10).unwrap_or_default();
    panel
}

/// [`pr_status_for`] plus that PR's review threads. The PR queue's fetch: it
/// needs threads to classify "changes requested" and to feed the review agent,
/// but never the repo's issue list.
pub fn pr_status_with_threads(loc: &GitLoc, number: u64) -> PrPanel {
    let mut panel = pr_status_for(loc, number);
    if let PanelState::Pr(pr) = &panel.state
        && let Some((owner, repo)) = owner_repo_from_url(&pr.url)
    {
        panel.threads = review_threads(loc, &owner, &repo, pr.number).unwrap_or_default();
    }
    panel
}

/// The repo's open PRs, one header per branch
/// (`gh pr list --json … --limit <n>`).
pub fn pr_list(loc: &GitLoc, limit: usize) -> Result<Vec<PrHeader>, GhError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let limit = limit.to_string();
    let origin = origin_identity(loc)?;
    let mut args = vec![
        "pr".to_string(),
        "list".to_string(),
        "--json".to_string(),
        "number,headRefName,state,url,isDraft".to_string(),
        "--limit".to_string(),
        limit,
    ];
    let scope = scope_for_identity(&origin)
        .ok_or(GhError::NotConfigured("origin repository scope".into()))?;
    args.extend(["--repo".to_string(), scope]);
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    let json = gh_out(loc, &argv)?;
    let rows: Vec<PrHeader> = serde_json::from_str(&json)
        .map_err(|_| GhError::NotConfigured("malformed gh PR list response".into()))?;
    if rows.iter().any(|row| {
        row.number == 0
            || row.head_ref.is_empty()
            || repo_identity_from_pr_url(&row.url).is_none_or(|identity| !identity.matches(&origin))
    }) {
        return Err(GhError::NotConfigured(
            "PR list response identity is malformed".into(),
        ));
    }
    Ok(rows)
}

/// The state (`OPEN`/`MERGED`/`CLOSED`) of the PR for `branch`, via
/// `gh pr view <branch> --json state`. `None` when there's no PR or `gh`
/// fails. Used by the on-merge auto-clean to resolve the precise outcome when a
/// branch drops out of the open-PR set (merged vs closed-without-merge).
pub fn pr_state_for_branch(loc: &GitLoc, branch: &str) -> Option<String> {
    let checkout = checkout_scope_for_branch(loc, branch).ok()?;
    let number = branch_pr_number(loc, &checkout).ok()?;
    let number = number.to_string();
    let mut args = vec!["pr", "view", number.as_str()];
    let scope = scope_for_checkout(&checkout).ok()?;
    args.extend(["--repo", scope.as_str()]);
    args.extend(["--json", "state"]);
    let json = gh_out(loc, &args).ok()?;
    let v: serde_json::Value = serde_json::from_str(&json).ok()?;
    v.get("state")?.as_str().map(str::to_string)
}

/// PR search for the unified work feed. `role_flag` is a single `gh search prs`
/// selector such as `"--review-requested=@me"` or `"--author=@me"`; results are
/// restricted to open PRs. When `repo` is `Some("owner/repo")` the search is
/// scoped to that repository (the default, repo-scoped feed); `None` searches
/// across every repo the user touches (the "all" toggle). `loc` supplies the
/// `gh` invocation context.
pub fn search_prs(
    loc: &GitLoc,
    role_flag: &str,
    repo: Option<&str>,
    limit: usize,
) -> Result<Vec<PrSearchRow>, GhError> {
    let limit = limit.to_string();
    let mut args: Vec<String> = vec![
        "search".into(),
        "prs".into(),
        role_flag.into(),
        "--state=open".into(),
        "--json".into(),
        "number,title,url,state,repository".into(),
        "--limit".into(),
        limit,
    ];
    if let Some(nwo) = repo.filter(|r| !r.is_empty()) {
        args.push(format!("--repo={nwo}"));
    }
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    let json = gh_out(loc, &argv)?;
    Ok(parse_pr_search(&json))
}

/// The `owner/repo` (nameWithOwner) of a worktree's `origin` remote, or `None`
/// when there is no origin or it is not a recognizable forge URL. Used to scope
/// the "My Work" feed / PR search to the current repository.
pub fn origin_nwo(loc: &GitLoc) -> Option<String> {
    nwo_from_remote_url(&loc.origin_url()?)
}

fn scope_for_identity(identity: &ForgeRepoIdentity) -> Option<String> {
    let path = identity.path.clone();
    (path.matches('/').count() == 1).then(|| format!("{}/{}", identity.host, path))
}

fn gh_repo_scope_origin(loc: &GitLoc) -> Result<String, GhError> {
    let identity = origin_identity(loc)?;
    scope_for_identity(&identity).ok_or(GhError::NotConfigured("origin repository scope".into()))
}

fn origin_identity(loc: &GitLoc) -> Result<ForgeRepoIdentity, GhError> {
    repo_identity_from_remote_url(
        &loc.origin_url()
            .ok_or(GhError::NotConfigured("origin repository".into()))?,
    )
    .ok_or(GhError::NotConfigured("origin repository identity".into()))
}

/// Resolve a branch through `gh pr list --head`, then use its number for all
/// subsequent operations. This removes the numeric-branch ambiguity of the
/// positional `gh pr view <selector>` grammar and scopes the lookup to the
/// origin repository.
fn scope_for_checkout(checkout: &ForgeCheckoutScope) -> Result<String, GhError> {
    scope_for_identity(&checkout.base).ok_or(GhError::NotConfigured(
        "repository scope is not owner/repo".into(),
    ))
}

fn branch_pr_number(loc: &GitLoc, checkout: &ForgeCheckoutScope) -> Result<u64, GhError> {
    let branch = checkout.branch.as_str();
    let scope = scope_for_checkout(checkout)?;
    let json = gh_out(
        loc,
        &[
            "pr",
            "list",
            "--head",
            branch,
            "--state",
            "all",
            "--json",
            "number,state,headRefName,headRepository,headRepositoryOwner",
            "--limit",
            "20",
            "--repo",
            &scope,
        ],
    )?;
    let rows: Vec<serde_json::Value> = serde_json::from_str(&json)
        .map_err(|_| GhError::Other("malformed gh PR list response".into()))?;
    let expected = &checkout.head;
    let complete_window = rows.len() < 20;
    let matched = rows
        .into_iter()
        .filter(|row| {
            row.get("headRefName").and_then(|v| v.as_str()) == Some(branch)
                && cli_head_repo_path(row)
                    .is_some_and(|repo| repo.eq_ignore_ascii_case(&expected.path))
        })
        .min_by_key(|row| row.get("state").and_then(|v| v.as_str()) != Some("OPEN"));
    match matched {
        Some(row) => row
            .get("number")
            .and_then(|number| number.as_u64())
            .filter(|number| *number > 0)
            .ok_or(GhError::NotConfigured(
                "matched PR omitted its number".into(),
            )),
        None if complete_window => Err(GhError::NoPr),
        None => Err(GhError::NotConfigured(
            "PR response window did not prove branch absence".into(),
        )),
    }
}

fn cli_head_repo_path(row: &serde_json::Value) -> Option<String> {
    row.pointer("/headRepository/nameWithOwner")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .or_else(|| {
            Some(format!(
                "{}/{}",
                row.pointer("/headRepositoryOwner/login")?.as_str()?,
                row.pointer("/headRepository/name")?.as_str()?
            ))
        })
}

/// Open the PR belonging to `branch` in the browser. Resolve the branch via a
/// scoped `--head` list first, then pass the verified number to `gh pr view`.
pub fn open_pr_for_branch(loc: &GitLoc, branch: &str) -> Result<(), GhError> {
    let checkout = checkout_scope_for_branch(loc, branch)?;
    let number = branch_pr_number(loc, &checkout)?;
    let number = number.to_string();
    let scope = scope_for_checkout(&checkout)?;
    let mut args = vec!["pr", "view", number.as_str()];
    args.extend(["--repo", scope.as_str()]);
    args.push("--web");
    gh_run(loc, &args)
}

/// The verified `<number> --repo <scope>` selector for the worktree's own PR.
///
/// A bare `gh pr <verb>` lets `gh` infer the PR from the branch's push/upstream
/// config, which can land on ANOTHER branch's PR (e.g. a worktree branch
/// auto-tracking `origin/main`). Resolve it the way [`pr_status_raw`] does --
/// captured checkout scope plus a scoped `--head` lookup -- so every mutating
/// verb names the exact PR and repository it acts on.
fn current_pr_target(loc: &GitLoc) -> Result<Vec<String>, GhError> {
    let checkout = checkout_scope(loc)?;
    let number = branch_pr_number(loc, &checkout)?;
    let scope = scope_for_checkout(&checkout)?;
    Ok(vec![number.to_string(), "--repo".into(), scope])
}

/// The `gh pr <verb>` selector for `pr`: an explicit number as given, or the
/// verified current-branch target from [`current_pr_target`].
fn pr_target(loc: &GitLoc, pr: PrRef) -> Result<Vec<String>, GhError> {
    match pr {
        PrRef::Number(n) => Ok(vec![n.to_string()]),
        PrRef::Current => current_pr_target(loc),
    }
}

/// `["pr", verb, <target>..., <rest>...]` as owned strings.
fn pr_cmd(verb: &str, target: &[String], rest: &[&str]) -> Vec<String> {
    let mut args = vec!["pr".to_owned(), verb.to_owned()];
    args.extend(target.iter().cloned());
    args.extend(rest.iter().map(|arg| (*arg).to_owned()));
    args
}

fn gh_run_owned(loc: &GitLoc, args: &[String]) -> Result<(), GhError> {
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    gh_run(loc, &argv)
}

fn gh_out_owned(loc: &GitLoc, args: &[String]) -> Result<String, GhError> {
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    gh_out(loc, &argv)
}

#[cfg(test)]
mod branch_resolution_tests {
    use super::{cli_head_repo_path, pr_status_raw};
    use crate::remote::GitLoc;
    use std::path::Path;

    fn git(dir: &Path, args: &[&str]) {
        // See the note in forge/checkout.rs: a fixture that inherits the
        // developer's `commit.gpgSign = true` blocks on gpg-agent and fails
        // ~60s later, so the suite's result depends on a cached passphrase.
        let status = crate::util::git_cmd(dir)
            .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed: {status}");
    }

    #[test]
    fn cli_head_identity_accepts_both_documented_json_shapes() {
        let compact = serde_json::json!({
            "headRepository": {"nameWithOwner": "user/fork"}
        });
        assert_eq!(cli_head_repo_path(&compact).as_deref(), Some("user/fork"));
        let expanded = serde_json::json!({
            "headRepository": {"name": "fork"},
            "headRepositoryOwner": {"login": "user"}
        });
        assert_eq!(cli_head_repo_path(&expanded).as_deref(), Some("user/fork"));
        assert_eq!(cli_head_repo_path(&serde_json::json!({})), None);
    }

    #[test]
    fn fake_gh_resolves_numeric_branch_in_scoped_fork() {
        let dir = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let gh = bin.path().join("gh");
        std::fs::write(
            &gh,
            r#"#!/bin/sh
case "$1 $2" in
  "pr list") printf '%s\n' "$@" >> "$FAKE_GH_LOG"; printf '%s\n' '[{"number":42,"state":"OPEN","headRefName":"123","headRepository":{"nameWithOwner":"user/fork"}}]' ;;
  "pr view") printf '%s\n' "$@" >> "$FAKE_GH_LOG"; printf '%s\n' '{"number":42,"title":"scope","state":"OPEN","url":"https://github.com/org/base/pull/42","headRefName":"123","baseRefName":"main"}' ;;
esac
"#,
        )
        .unwrap();
        if crate::fsperm::make_executable_for_test(&gh).is_err() {
            return;
        }
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["config", "user.name", "scope-test"]);
        git(
            dir.path(),
            &["config", "user.email", "scope@example.invalid"],
        );
        std::fs::write(dir.path().join("README"), "scope\n").unwrap();
        git(dir.path(), &["add", "README"]);
        git(dir.path(), &["commit", "-qm", "scope"]);
        git(dir.path(), &["branch", "-M", "123"]);
        git(
            dir.path(),
            &["remote", "add", "origin", "git@github.com:user/fork.git"],
        );
        git(
            dir.path(),
            &[
                "remote",
                "add",
                "upstream",
                "https://github.com/org/base.git",
            ],
        );
        git(dir.path(), &["config", "branch.123.remote", "upstream"]);
        git(dir.path(), &["config", "branch.123.pushRemote", "origin"]);

        let old_path = std::env::var_os("PATH").unwrap_or_default();
        let path = format!("{}:{}", bin.path().display(), old_path.to_string_lossy());
        let log = bin.path().join("args");
        let log = log.to_string_lossy().into_owned();
        let _env = crate::testenv::EnvGuard::set(&[("PATH", &path), ("FAKE_GH_LOG", &log)]);
        let result = pr_status_raw(&GitLoc::Local(dir.path().to_path_buf()), None);
        let status = result.unwrap();
        assert_eq!(status.number, 42);
        assert_eq!(status.head_ref_name, "123");
        let args = std::fs::read_to_string(&log).unwrap();
        assert!(args.contains("--repo\ngithub.com/org/base\n"));
    }
}

const THREADS_QUERY: &str = "query($owner:String!,$name:String!,$number:Int!){\
repository(owner:$owner,name:$name){pullRequest(number:$number){\
reviewThreads(first:20){nodes{isResolved comments(first:1){nodes{\
author{login} path line body createdAt}}}}}}}";

#[cfg(test)]
mod deadline_tests {
    use super::{
        GH_DIFF_OUTPUT_CAP, GH_DIFF_TIMEOUT, GH_MUTATION_OUTPUT_CAP, GH_MUTATION_TIMEOUT,
        GH_READ_OUTPUT_CAP, GH_READ_TIMEOUT, deadline_for,
    };
    use std::time::Duration;

    #[test]
    fn deadline_for_covers_every_github_cli_verb() {
        let read_only = [
            ["pr", "list"].as_slice(),
            ["pr", "view"].as_slice(),
            ["pr", "status"].as_slice(),
            ["pr", "checks"].as_slice(),
            ["run", "list"].as_slice(),
            ["run", "view"].as_slice(),
            ["issue", "list"].as_slice(),
            ["issue", "view"].as_slice(),
            ["api", "notifications"].as_slice(),
            ["api", "user", "--method", "GET"].as_slice(),
            [
                "api",
                "graphql",
                "-f",
                "query=query($owner:String!){x}",
                "-f",
                "owner=o",
            ]
            .as_slice(),
            [
                "api",
                "graphql",
                "--hostname",
                "h",
                "-f",
                "query=query{viewer{login}}",
            ]
            .as_slice(),
            ["search", "prs"].as_slice(),
        ];
        for args in read_only {
            assert_eq!(
                deadline_for(args),
                (GH_READ_TIMEOUT, GH_READ_OUTPUT_CAP),
                "expected read-only policy for {args:?}"
            );
        }

        for args in [["pr", "diff"].as_slice(), ["pr", "diff", "42"].as_slice()] {
            assert_eq!(
                deadline_for(args),
                (GH_DIFF_TIMEOUT, GH_DIFF_OUTPUT_CAP),
                "expected diff policy for {args:?}"
            );
        }

        let mutations = [
            ["pr", "merge"].as_slice(),
            ["pr", "create"].as_slice(),
            ["pr", "close"].as_slice(),
            ["pr", "reopen"].as_slice(),
            ["pr", "ready"].as_slice(),
            ["pr", "edit"].as_slice(),
            ["pr", "review"].as_slice(),
            ["pr", "comment"].as_slice(),
            ["run", "rerun"].as_slice(),
            ["workflow", "run"].as_slice(),
            ["issue", "create"].as_slice(),
            ["issue", "comment", "7"].as_slice(),
            ["api", "graphql", "-f", "query=mutation"].as_slice(),
            [
                "api",
                "graphql",
                "-f",
                "query=mutation($threadId:ID!){x}",
                "-f",
                "threadId=1",
            ]
            .as_slice(),
            ["api", "repos/x/y", "-F", "number=1"].as_slice(),
            ["api", "repos/x/y", "-X", "POST"].as_slice(),
            ["api", "repos/x/y", "--method", "PATCH"].as_slice(),
        ];
        for args in mutations {
            assert_eq!(
                deadline_for(args),
                (GH_MUTATION_TIMEOUT, GH_MUTATION_OUTPUT_CAP),
                "expected mutation policy for {args:?}"
            );
        }

        assert_eq!(
            deadline_for(&["api", "repos/x/y", "-X", "GET"]),
            (GH_READ_TIMEOUT, GH_READ_OUTPUT_CAP)
        );
        assert_eq!(
            deadline_for(&["api", "repos/x/y", "--method=GET"]),
            (GH_READ_TIMEOUT, GH_READ_OUTPUT_CAP)
        );
        assert_eq!(
            deadline_for(&["unknown", "verb"]),
            (GH_READ_TIMEOUT, GH_READ_OUTPUT_CAP)
        );
        assert_eq!(deadline_for(&[]), (GH_READ_TIMEOUT, GH_READ_OUTPUT_CAP));
        assert_eq!(Duration::from_secs(30), GH_READ_TIMEOUT);
    }
}

#[cfg(test)]
mod bounded_probe_tests {
    use super::{GhError, gh_bounded, whoami_with_timeout};
    use crate::remote::GitLoc;
    use std::process::Command;
    use std::time::{Duration, Instant};

    #[test]
    fn bounded_read_call_times_out_and_reaps_exec_sleep() {
        if !crate::testenv::require_or_skip("Unix shell process-group fixture", !cfg!(windows)) {
            return;
        }
        let bin = tempfile::tempdir().unwrap();
        let worktree = tempfile::tempdir().unwrap();
        let gh = bin.path().join("gh");
        std::fs::write(
            &gh,
            "#!/bin/sh\nprintf '%s\\n' \"$$\" > \"$GH_SLEEP_PID_FILE\"\nexec sleep 30\n",
        )
        .unwrap();
        if crate::fsperm::set_mode_for_test(&gh, 0o755).is_err() {
            return;
        }
        let old_path = std::env::var_os("PATH").unwrap_or_default();
        let path = format!("{}:{}", bin.path().display(), old_path.to_string_lossy());
        let pid_file = bin.path().join("sleep.pid");
        let pid_path = pid_file.to_string_lossy().into_owned();
        let _env =
            crate::testenv::EnvGuard::set(&[("PATH", &path), ("GH_SLEEP_PID_FILE", &pid_path)]);

        let started = Instant::now();
        let error = gh_bounded(
            &GitLoc::Local(worktree.path().to_path_buf()),
            &["pr", "list"],
            Duration::from_secs(1),
            4096,
        )
        .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(matches!(error, GhError::Other(message) if message == "gh pr timed out after 1s"));
        let pid = std::fs::read_to_string(&pid_file)
            .expect("fake gh did not record its pid")
            .trim()
            .parse::<u32>()
            .expect("fake gh recorded an invalid pid");
        let gone_by = Instant::now() + Duration::from_secs(2);
        loop {
            let alive = Command::new("kill")
                .args(["-0", &pid.to_string()])
                .status()
                .expect("kill is available for the Unix fixture");
            if !alive.success() {
                break;
            }
            assert!(Instant::now() < gone_by, "timed-out gh process survived");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn bounded_gh_call_rejects_output_over_cap() {
        let bin = tempfile::tempdir().unwrap();
        let worktree = tempfile::tempdir().unwrap();
        let gh = bin.path().join("gh");
        std::fs::write(
            &gh,
            "#!/bin/sh\nprintf '%s\\n' '0123456789012345678901234567890123456789012345678901234567890123456789'\n",
        )
        .unwrap();
        if crate::fsperm::set_mode_for_test(&gh, 0o755).is_err() {
            return;
        }
        let old_path = std::env::var_os("PATH").unwrap_or_default();
        let path = format!("{}:{}", bin.path().display(), old_path.to_string_lossy());
        let _env = crate::testenv::EnvGuard::set(&[("PATH", &path)]);

        let error = gh_bounded(
            &GitLoc::Local(worktree.path().to_path_buf()),
            &["pr", "list"],
            Duration::from_secs(1),
            64,
        )
        .unwrap_err();
        assert!(
            matches!(error, GhError::Other(message) if message.contains("gh pr exceeded its output bound"))
        );
    }

    #[test]
    fn whoami_bounded_times_out_and_kills_the_gh_process_group() {
        if !crate::testenv::require_or_skip("Unix shell process-group fixture", !cfg!(windows)) {
            return;
        }
        let bin = tempfile::tempdir().unwrap();
        let worktree = tempfile::tempdir().unwrap();
        let gh = bin.path().join("gh");
        std::fs::write(
            &gh,
            "#!/bin/sh\nsleep 30 &\nprintf '%s\\n' \"$!\" > \"$GH_SLEEP_PID_FILE\"\nwait\n",
        )
        .unwrap();
        if crate::fsperm::set_mode_for_test(&gh, 0o755).is_err() {
            return;
        }
        let pid_file = bin.path().join("sleep.pid");
        let old_path = std::env::var_os("PATH").unwrap_or_default();
        let path = format!("{}:{}", bin.path().display(), old_path.to_string_lossy());
        let pid_path = pid_file.to_string_lossy().into_owned();
        let _env =
            crate::testenv::EnvGuard::set(&[("PATH", &path), ("GH_SLEEP_PID_FILE", &pid_path)]);

        let started = Instant::now();
        let error = whoami_with_timeout(
            &GitLoc::Local(worktree.path().to_path_buf()),
            Duration::from_secs(1),
        )
        .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(matches!(error, GhError::Other(message) if message.contains("timed out")));

        let pid = std::fs::read_to_string(&pid_file)
            .expect("fake gh did not record sleep pid")
            .trim()
            .parse::<u32>()
            .expect("fake gh recorded an invalid sleep pid");
        let gone_by = Instant::now() + Duration::from_secs(2);
        loop {
            let alive = Command::new("kill")
                .args(["-0", &pid.to_string()])
                .status()
                .expect("kill is available for the Unix fixture");
            if !alive.success() {
                break;
            }
            assert!(
                Instant::now() < gone_by,
                "sleep child survived bounded gh probe"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn whoami_deadline_does_not_wait_for_origin_lookup() {
        if !crate::testenv::require_or_skip("Unix shell process fixture", !cfg!(windows)) {
            return;
        }
        let bin = tempfile::tempdir().unwrap();
        let worktree = tempfile::tempdir().unwrap();
        let fake_git = bin.path().join("git");
        std::fs::write(
            &fake_git,
            "#!/bin/sh\nprintf '%s\\n' called > \"$FAKE_GIT_LOG\"\nexec sleep 10\n",
        )
        .unwrap();
        let gh = bin.path().join("gh");
        std::fs::write(&gh, "#!/bin/sh\nprintf '%s\\n' viewer\n").unwrap();
        if crate::fsperm::make_executable_for_test(&fake_git).is_err()
            || crate::fsperm::make_executable_for_test(&gh).is_err()
        {
            return;
        }
        let git_log = bin.path().join("git-calls").to_string_lossy().into_owned();
        let _env = crate::testenv::EnvGuard::prepend_path_and_set(
            bin.path(),
            &[("FAKE_GIT_LOG", &git_log)],
        );
        let started = Instant::now();
        assert_eq!(
            whoami_with_timeout(
                &GitLoc::Local(worktree.path().to_path_buf()),
                Duration::from_secs(3),
            )
            .unwrap(),
            "viewer"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!std::path::Path::new(&git_log).exists());
    }

    #[test]
    fn bounded_gh_probe_rejects_successful_leader_with_live_child() {
        if !crate::testenv::require_or_skip("Unix shell process-group fixture", !cfg!(windows)) {
            return;
        }
        let bin = tempfile::tempdir().unwrap();
        let worktree = tempfile::tempdir().unwrap();
        let gh = bin.path().join("gh");
        std::fs::write(&gh, "#!/bin/sh\nsleep 30 &\nexit 0\n").unwrap();
        if crate::fsperm::set_mode_for_test(&gh, 0o755).is_err() {
            return;
        }
        let old_path = std::env::var_os("PATH").unwrap_or_default();
        let path = format!("{}:{}", bin.path().display(), old_path.to_string_lossy());
        let _env = crate::testenv::EnvGuard::set(&[("PATH", &path)]);

        let error = whoami_with_timeout(
            &GitLoc::Local(worktree.path().to_path_buf()),
            Duration::from_secs(1),
        )
        .unwrap_err();
        assert_eq!(
            error,
            GhError::Other(
                "gh exited but a child process kept running or held its output open".into()
            )
        );
    }

    #[test]
    fn missing_local_worktree_is_not_reported_as_gh_not_installed() {
        let bin = tempfile::tempdir().unwrap();
        let gh = bin.path().join("gh");
        std::fs::write(&gh, "#!/bin/sh\nexit 0\n").unwrap();
        if crate::fsperm::set_mode_for_test(&gh, 0o755).is_err() {
            return;
        }
        let old_path = std::env::var_os("PATH").unwrap_or_default();
        let path = format!("{}:{}", bin.path().display(), old_path.to_string_lossy());
        let _env = crate::testenv::EnvGuard::set(&[("PATH", &path)]);
        let gone = bin.path().join("removed-worktree");
        let error = gh_bounded(
            &GitLoc::Local(gone.clone()),
            &["pr", "list"],
            Duration::from_secs(5),
            4096,
        )
        .unwrap_err();
        assert_eq!(
            error,
            GhError::Other(format!("worktree directory is missing: {}", gone.display()))
        );
    }

    #[test]
    fn remote_cd_failure_is_not_reported_as_gh_not_installed() {
        for stderr in [
            "bash: line 1: cd: /r/wt: no such file or directory",
            "sh: 1: cd: can't cd to /r/wt",
        ] {
            assert_eq!(super::classify(stderr), GhError::Other(stderr.into()));
        }
        assert_eq!(
            super::classify("bash: line 1: gh: command not found"),
            GhError::NotInstalled
        );
        assert_eq!(
            super::classify("ssh: could not resolve hostname buildcd: name or service not known"),
            GhError::Offline
        );
    }

    #[test]
    fn names_inside_quotes_do_not_select_an_error_class() {
        // A repository or branch whose name holds a class keyword does not
        // turn a plain GitHub answer into an authentication failure.
        for stderr in [
            "graphql: could not resolve to a repository with the name 'acme/sso-authentication'. (repository)",
            "a pull request for branch \"authentication\" into branch \"main\" already exists",
            "a pull request for branch \"fix\\\"authentication\" into branch \"main\" already exists",
        ] {
            assert_eq!(
                super::classify(stderr),
                GhError::Other(stderr.into()),
                "{stderr}"
            );
        }
        // Text outside quotes still classifies; apostrophes open no span.
        assert_eq!(
            super::classify("no pull requests found for branch \"feature\""),
            GhError::NoPr
        );
        assert_eq!(
            super::classify(
                "get \"https://api.github.com/graphql\": dial tcp: lookup api.github.com: no such host"
            ),
            GhError::Offline
        );
        assert_eq!(
            super::classify("can't continue: requires authentication (http 401)"),
            GhError::NotAuthenticated
        );
    }

    #[test]
    fn unreachable_or_timed_out_connections_classify_as_offline() {
        for stderr in [
            "post \"https://api.github.com/graphql\": dial tcp 140.82.112.6:443: connect: no route to host",
            "ssh: connect to host build-host-1 port 22: no route to host",
            "ssh: connect to host build-host-1 port 22: connection timed out",
            "ssh: connect to host build-host-1 port 22: operation timed out",
            "kex_exchange_identification: read: connection reset by peer",
            "dial tcp 10.0.0.1:443: connect: host is down",
        ] {
            assert_eq!(super::classify(stderr), GhError::Offline, "{stderr}");
        }
    }

    #[test]
    fn http_server_errors_are_not_offline_even_with_timeout_text() {
        for stderr in [
            "gh: http 504: operation timed out (https://api.github.com/graphql)",
            "gh: http 503: connection reset by peer",
        ] {
            assert_eq!(
                super::classify(stderr),
                GhError::Other(stderr.into()),
                "{stderr}"
            );
        }
    }

    #[test]
    fn long_quoted_line_classifies_in_linear_time() {
        let stderr = "\"x\" ".repeat(1_000_000);
        let started = Instant::now();
        let error = super::classify(&stderr);
        let elapsed = started.elapsed();
        assert!(
            matches!(&error, GhError::Other(_)),
            "unexpected class: {error:?}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "classify took {elapsed:?} on a long quoted line"
        );
    }

    #[test]
    fn silent_gh_failure_reports_what_failed() {
        if !crate::testenv::require_or_skip("Unix shell process fixture", !cfg!(windows)) {
            return;
        }
        let bin = tempfile::tempdir().unwrap();
        let worktree = tempfile::tempdir().unwrap();
        let gh = bin.path().join("gh");
        std::fs::write(&gh, "#!/bin/sh\nexit 3\n").unwrap();
        if crate::fsperm::make_executable_for_test(&gh).is_err() {
            return;
        }
        let _env = crate::testenv::EnvGuard::prepend_path_and_set(bin.path(), &[]);
        let error = gh_bounded(
            &GitLoc::Local(worktree.path().to_path_buf()),
            &["pr", "view"],
            Duration::from_secs(10),
            4096,
        )
        .unwrap_err();
        let GhError::Other(message) = error else {
            panic!("expected Other, got {error:?}");
        };
        assert!(
            message.starts_with("gh pr failed with no error output"),
            "{message}"
        );
        assert!(message.contains('3'), "{message}");
    }

    #[test]
    fn bounded_gh_probe_maps_spawn_failure() {
        let worktree = tempfile::tempdir().unwrap();
        let empty_path = tempfile::tempdir().unwrap();
        let path = empty_path.path().to_string_lossy().into_owned();
        let _env = crate::testenv::EnvGuard::set(&[("PATH", &path)]);
        let error = super::gh_bounded(
            &GitLoc::Local(worktree.path().to_path_buf()),
            &["api", "user"],
            Duration::from_millis(50),
            4096,
        )
        .unwrap_err();
        assert_eq!(error, GhError::NotInstalled);
    }
}

#[cfg(test)]
mod api_host_tests {
    use super::{add_line_comment_for, review_threads_for, whoami_with_timeout};
    use crate::remote::GitLoc;
    use std::path::Path;
    use std::time::Duration;

    fn repo_with_origin(dir: &Path, origin: &str) {
        for args in [
            ["init", "-q"].as_slice(),
            ["remote", "add", "origin", origin].as_slice(),
        ] {
            let status = crate::util::git_cmd(dir).args(args).status().unwrap();
            assert!(status.success(), "git {args:?} failed: {status}");
        }
    }

    /// Run the api helpers against a fake `gh` and return its logged argv.
    fn api_argv(origin: &str, enterprise: bool) -> Option<String> {
        let dir = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let gh = bin.path().join("gh");
        std::fs::write(
            &gh,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> \"$FAKE_GH_LOG\"\nprintf '%s\\n' '{}'\n",
        )
        .unwrap();
        if crate::fsperm::make_executable_for_test(&gh).is_err() {
            return None;
        }
        let log = bin.path().join("args").to_string_lossy().into_owned();
        let _env = crate::testenv::EnvGuard::prepend_path_and_set(
            bin.path(),
            &[("FAKE_GH_LOG", &log), ("GH_HOST", "ambient.example")],
        );
        repo_with_origin(dir.path(), origin);
        let loc = GitLoc::Local(dir.path().to_path_buf());
        review_threads_for(&loc, "org", "repo", 7, enterprise).unwrap();
        add_line_comment_for(
            &loc,
            "org",
            "repo",
            7,
            "abc",
            "src/lib.rs",
            3,
            "note",
            enterprise,
        )
        .unwrap();
        whoami_with_timeout(&loc, Duration::from_secs(10)).unwrap();
        Some(std::fs::read_to_string(&log).unwrap())
    }

    #[test]
    fn enterprise_origin_pins_repository_api_calls_to_its_host() {
        let Some(log) = api_argv("git@example-host:org/repo.git", true) else {
            return;
        };
        let calls = log.matches("api\n").count();
        assert_eq!(calls, 3, "{log}");
        assert_eq!(
            log.matches("api\ngraphql\n--hostname\nexample-host\n")
                .count(),
            1,
            "{log}"
        );
        assert!(
            log.contains("api\n--hostname\nexample-host\n-X\nPOST\n"),
            "{log}"
        );
        assert!(log.contains("api\nuser\n--jq\n.login\n"), "{log}");
    }

    #[test]
    fn public_origin_overrides_ambient_gh_host_for_repository_requests() {
        let Some(log) = api_argv("https://github.com/org/repo.git", false) else {
            return;
        };
        assert_eq!(log.matches("api\n").count(), 3, "{log}");
        assert_eq!(log.matches("--hostname\ngithub.com\n").count(), 2, "{log}");
        assert!(!log.contains("ambient.example"), "{log}");
        assert!(log.contains("api\nuser\n--jq\n.login\n"), "{log}");
    }

    #[test]
    fn unconfigured_origin_cannot_select_authenticated_api_host() {
        let dir = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let gh = bin.path().join("gh");
        std::fs::write(
            &gh,
            "#!/bin/sh\nprintf '%s\\n' called >> \"$FAKE_GH_LOG\"\n",
        )
        .unwrap();
        if crate::fsperm::make_executable_for_test(&gh).is_err() {
            return;
        }
        let log = bin.path().join("calls").to_string_lossy().into_owned();
        let _env = crate::testenv::EnvGuard::prepend_path_and_set(
            bin.path(),
            &[("FAKE_GH_LOG", &log), ("GH_HOST", "ambient.example")],
        );
        repo_with_origin(dir.path(), "git@unconfigured-host:org/repo.git");
        let loc = GitLoc::Local(dir.path().to_path_buf());
        let error = add_line_comment_for(
            &loc,
            "org",
            "repo",
            7,
            "abc",
            "src/lib.rs",
            3,
            "note",
            false,
        )
        .unwrap_err();
        assert!(matches!(error, super::GhError::NotConfigured(_)));
        assert!(!std::path::Path::new(&log).exists());
    }

    #[test]
    fn api_builder_keeps_graphql_query_and_mutation_deadlines() {
        use super::{
            GH_MUTATION_OUTPUT_CAP, GH_MUTATION_TIMEOUT, GH_READ_OUTPUT_CAP, GH_READ_TIMEOUT,
        };
        let dir = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let _env = crate::testenv::EnvGuard::prepend_path_and_set(bin.path(), &[]);
        repo_with_origin(dir.path(), "git@example-host:org/repo.git");
        let loc = GitLoc::Local(dir.path().to_path_buf());
        for (query, expected) in [
            (
                "query= query { viewer { login } }",
                (GH_READ_TIMEOUT, GH_READ_OUTPUT_CAP),
            ),
            (
                "query=mutation { update { ok } }",
                (GH_MUTATION_TIMEOUT, GH_MUTATION_OUTPUT_CAP),
            ),
        ] {
            let args = super::api_args(&loc, &["graphql", "-f", query], true).unwrap();
            let argv = args.iter().map(String::as_str).collect::<Vec<_>>();
            assert_eq!(super::deadline_for(&argv), expected, "{argv:?}");
        }
    }
}

/// Fetch the viewer's GitHub notification threads (`gh api notifications` —
/// unread, participating). The caller filters to @mentions for this repo via
/// `parse_mention_notifications`. Subprocess seam; throttled by the caller.
pub fn fetch_gh_notifications(loc: &GitLoc) -> Result<String, GhError> {
    fetch_gh_notifications_for(loc, false)
}

fn fetch_gh_notifications_for(loc: &GitLoc, enterprise: bool) -> Result<String, GhError> {
    gh_api_out(
        loc,
        &["notifications?participating=true&per_page=50"],
        enterprise,
    )
}

/// Fetch the PR's review threads via `gh api graphql` (the `pr view` JSON
/// fields don't expose threads).
pub fn review_threads(
    loc: &GitLoc,
    owner: &str,
    repo: &str,
    number: u64,
) -> Result<Vec<ReviewThreadRow>, GhError> {
    review_threads_for(loc, owner, repo, number, false)
}

fn review_threads_for(
    loc: &GitLoc,
    owner: &str,
    repo: &str,
    number: u64,
    enterprise: bool,
) -> Result<Vec<ReviewThreadRow>, GhError> {
    let num = number.to_string();
    let owner_arg = format!("owner={owner}");
    let name_arg = format!("name={repo}");
    let num_arg = format!("number={num}");
    let query_arg = format!("query={THREADS_QUERY}");
    let json = gh_api_out(
        loc,
        &[
            "graphql", "-f", &query_arg, "-f", &owner_arg, "-f", &name_arg, "-F", &num_arg,
        ],
        enterprise,
    )?;
    Ok(parse_review_threads(&json))
}

/// Fetch a small page of open issues (`gh issue list --json …`).
pub fn issue_list(loc: &GitLoc, limit: usize) -> Result<Vec<IssueRow>, GhError> {
    let limit = limit.to_string();
    let json = gh_out(
        loc,
        &[
            "issue",
            "list",
            "--json",
            "number,title,labels",
            "--limit",
            &limit,
        ],
    )?;
    Ok(parse_issue_list(&json))
}

pub fn create_pr(loc: &GitLoc, o: &CreateOpts) -> Result<String, GhError> {
    let mut args: Vec<String> = vec!["pr".into(), "create".into()];
    if o.fill {
        args.push("--fill".into());
    }
    if o.draft {
        args.push("--draft".into());
    }
    if o.web {
        args.push("--web".into());
    }
    if let Some(t) = &o.title {
        args.push("--title".into());
        args.push(t.clone());
    }
    if let Some(b) = &o.body {
        args.push("--body".into());
        args.push(b.clone());
    }
    if let Some(b) = &o.base {
        args.push("--base".into());
        args.push(b.clone());
    }
    let refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    gh_out(loc, &refs)
}

pub fn open_pr(loc: &GitLoc) -> Result<(), GhError> {
    let target = current_pr_target(loc)?;
    gh_run_owned(loc, &pr_cmd("view", &target, &["--web"]))
}

pub fn approve_pr(loc: &GitLoc, body: Option<&str>) -> Result<(), GhError> {
    let mut rest = vec!["--approve"];
    if let Some(b) = body {
        rest.push("--body");
        rest.push(b);
    }
    let target = current_pr_target(loc)?;
    gh_run_owned(loc, &pr_cmd("review", &target, &rest))
}

pub fn merge_pr(
    loc: &GitLoc,
    method: MergeMethod,
    delete_branch: bool,
    auto: bool,
) -> Result<(), GhError> {
    let target = current_pr_target(loc)?;
    gh_run_owned(loc, &merge_args(&target, method, delete_branch, None, auto))
        .map(|()| cleanup_current_branch_after_merge(loc, &target, delete_branch, auto))
}

/// Best-effort local branch cleanup after an immediate merge. `gh pr merge`
/// disables its local cleanup whenever `--repo` is set, so keep that verified
/// selector on the merge and reproduce the safe primary-worktree case here.
fn cleanup_current_branch_after_merge(
    loc: &GitLoc,
    target: &[String],
    delete_branch: bool,
    auto: bool,
) {
    if !delete_branch || auto {
        return;
    }
    let view = pr_cmd("view", target, &["--json", "state,headRefName,baseRefName"]);
    let Ok(json) = gh_out_owned(loc, &view) else {
        return;
    };
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct CleanupPr {
        state: String,
        head_ref_name: String,
        base_ref_name: String,
    }
    let Ok(pr) = serde_json::from_str::<CleanupPr>(&json) else {
        return;
    };
    if pr.state != "MERGED" || pr.head_ref_name.is_empty() || pr.base_ref_name.is_empty() {
        return;
    }
    let Ok(worktrees) = loc.git_text(&["worktree", "list", "--porcelain", "-z"]) else {
        return;
    };
    let Some(entries) = crate::util::parse_worktree_entries(&worktrees) else {
        return;
    };
    let current_path = loc.path();
    let Some(current) = entries.iter().find(|entry| entry.path == current_path) else {
        return;
    };
    let checked_out_head = entries.iter().any(|entry| {
        entry.branch.as_deref() == Some(pr.head_ref_name.as_str()) && entry.path != current_path
    });
    let base_checked_out_elsewhere = entries.iter().any(|entry| {
        entry.branch.as_deref() == Some(pr.base_ref_name.as_str()) && entry.path != current_path
    });
    if checked_out_head || base_checked_out_elsewhere {
        return;
    }
    if current.branch.as_deref() == Some(pr.head_ref_name.as_str()) {
        // gh leaves the branch alone in linked worktrees. In the primary
        // worktree, switch to the base only when the checkout is clean.
        let Ok(status) = loc.git_text(&["status", "--porcelain", "--untracked-files=all"]) else {
            return;
        };
        if entries
            .first()
            .is_none_or(|entry| entry.path != current_path)
            || !status.is_empty()
            || !git_action(
                loc,
                &[
                    "-c",
                    "core.hooksPath=/dev/null",
                    "switch",
                    "--quiet",
                    &pr.base_ref_name,
                ],
            )
        {
            return;
        }
    }
    let _deleted = git_action(
        loc,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "branch",
            "-D",
            "--",
            &pr.head_ref_name,
        ],
    );
}

fn git_action(loc: &GitLoc, args: &[&str]) -> bool {
    let mut fenced_args = Vec::with_capacity(args.len() + 2);
    if loc.is_remote() {
        fenced_args.extend(["-c", "core.fsmonitor=false"]);
    }
    fenced_args.extend_from_slice(args);
    let cancel = AtomicBool::new(false);
    let outcome = loc.git_run(
        &fenced_args,
        &crate::git_run::GitPolicy {
            deadline: Duration::from_secs(60),
            stdout_cap: crate::git_run::IDENTITY_STDOUT_CAP,
            stderr_tail: 16 * 1024,
            empty_ok: true,
        },
        &cancel,
    );
    outcome.is_success()
}

/// Convert the worktree's PR to a draft (`draft = true`) or mark it ready for
/// review (`draft = false`). Ported from the forge-features work.
pub fn set_draft_pr(loc: &GitLoc, draft: bool) -> Result<(), GhError> {
    let target = current_pr_target(loc)?;
    gh_run_owned(loc, &ready_args(&target, draft))
}

/// `gh pr ready <target>` marks ready; `--undo` converts back to draft.
fn ready_args(target: &[String], draft: bool) -> Vec<String> {
    pr_cmd("ready", target, if draft { &["--undo"] } else { &[] })
}

/// `gh pr merge <target> --auto <method>` or `--disable-auto`.
fn auto_merge_args(target: &[String], enable: bool, method: MergeMethod) -> Vec<String> {
    if enable {
        pr_cmd("merge", target, &["--auto", method.flag()])
    } else {
        pr_cmd("merge", target, &["--disable-auto"])
    }
}

/// Enable (`enable = true`) or disable auto-merge for the worktree's PR.
pub fn set_auto_merge(loc: &GitLoc, enable: bool) -> Result<(), GhError> {
    let target = current_pr_target(loc)?;
    gh_run_owned(loc, &auto_merge_args(&target, enable, MergeMethod::Squash))
}

/// Print review comments / reviews as JSON.
pub fn reviews(loc: &GitLoc) -> Result<String, GhError> {
    let target = current_pr_target(loc)?;
    gh_out_owned(
        loc,
        &pr_cmd(
            "view",
            &target,
            &["--json", "reviews,latestReviews,comments"],
        ),
    )
}

const CONVERSATION_QUERY: &str = "query($owner:String!,$name:String!,$number:Int!){\
repository(owner:$owner,name:$name){pullRequest(number:$number){\
comments(first:100){nodes{author{login} body createdAt}}\
reviews(first:100){nodes{author{login} state body submittedAt} pageInfo{hasNextPage endCursor}}\
reviewThreads(first:100){pageInfo{hasNextPage} nodes{id isResolved path line \
comments(last:64){nodes{id author{login} body createdAt diffHunk}}}}}}}";

/// Fetch the deep conversation feed (comments + reviews + review threads) in one
/// `gh api graphql` round trip.
pub fn conversation(
    loc: &GitLoc,
    owner: &str,
    repo: &str,
    number: u64,
) -> Result<PrConversation, GhError> {
    conversation_for(loc, owner, repo, number, false)
}

fn conversation_for(
    loc: &GitLoc,
    owner: &str,
    repo: &str,
    number: u64,
    enterprise: bool,
) -> Result<PrConversation, GhError> {
    let num = number.to_string();
    let owner_arg = format!("owner={owner}");
    let name_arg = format!("name={repo}");
    let num_arg = format!("number={num}");
    let query_arg = format!("query={CONVERSATION_QUERY}");
    let json = gh_api_out(
        loc,
        &[
            "graphql", "-f", &query_arg, "-f", &owner_arg, "-f", &name_arg, "-F", &num_arg,
        ],
        enterprise,
    )?;
    let v: serde_json::Value =
        serde_json::from_str(&json).map_err(|e| GhError::Other(format!("parse error: {e}")))?;
    Ok(parse_conversation(&v))
}

/// Fetch the PR's unified diff (`gh pr diff`) and parse it into a [`PrDiff`].
pub fn pr_diff(loc: &GitLoc) -> Result<PrDiff, GhError> {
    let target = current_pr_target(loc)?;
    let raw = gh_out_owned(loc, &pr_cmd("diff", &target, &[]))?;
    Ok(parse_unified_diff(&raw))
}

/// Post a PR-level comment (`gh pr comment <n> --repo <scope> --body <body>`).
pub fn comment_pr(loc: &GitLoc, body: &str) -> Result<(), GhError> {
    let target = current_pr_target(loc)?;
    gh_run_owned(loc, &pr_cmd("comment", &target, &["--body", body]))
}

/// Submit a review with an explicit state + optional body. `gh` requires a body
/// for `--request-changes` and `--comment`; we surface that as a clear error
/// rather than a raw `gh` failure.
pub fn submit_review(loc: &GitLoc, state: ReviewState, body: Option<&str>) -> Result<(), GhError> {
    let body = review_body(state, body)?;
    let target = current_pr_target(loc)?;
    gh_run_owned(loc, &review_args(&target, state, body))
}

/// The trimmed review body, or the clear "body required" error for a
/// request-changes / comment review whose body is missing or blank.
fn review_body(state: ReviewState, body: Option<&str>) -> Result<Option<&str>, GhError> {
    let body = body.map(str::trim).filter(|b| !b.is_empty());
    if matches!(state, ReviewState::RequestChanges | ReviewState::Comment) && body.is_none() {
        return Err(GhError::Other(
            "a review body is required for request-changes / comment".into(),
        ));
    }
    Ok(body)
}

fn review_args(target: &[String], state: ReviewState, body: Option<&str>) -> Vec<String> {
    let mut rest = vec![state.flag()];
    if let Some(b) = body {
        rest.push("--body");
        rest.push(b);
    }
    pr_cmd("review", target, &rest)
}

const THREAD_REPLY_MUTATION: &str = "mutation($threadId:ID!,$body:String!){\
addPullRequestReviewThreadReply(input:{pullRequestReviewThreadId:$threadId,body:$body}){\
comment{id}}}";

const THREAD_REPLY_RESOLVE_MUTATION: &str = "mutation($threadId:ID!,$body:String!){\
reply:addPullRequestReviewThreadReply(input:{pullRequestReviewThreadId:$threadId,body:$body}){\
comment{id}} resolve:resolveReviewThread(input:{threadId:$threadId}){thread{id isResolved}}}";
const MAX_REVIEW_RESOLVE_REPLY_CHARS: usize = 4 * 1024;

/// Reply to an existing review thread via the GraphQL mutation (the CLI has no
/// thread-reply verb). `thread_id` is the review-thread node id.
pub fn reply_to_thread(loc: &GitLoc, thread_id: &str, body: &str) -> Result<(), GhError> {
    reply_to_thread_for(loc, thread_id, body, false)
}

fn reply_to_thread_for(
    loc: &GitLoc,
    thread_id: &str,
    body: &str,
    enterprise: bool,
) -> Result<(), GhError> {
    let query_arg = format!("query={THREAD_REPLY_MUTATION}");
    let id_arg = format!("threadId={thread_id}");
    let body_arg = format!("body={body}");
    gh_api_out(
        loc,
        &["graphql", "-f", &query_arg, "-f", &id_arg, "-f", &body_arg],
        enterprise,
    )
    .map(|_| ())
}

/// Reply to and resolve one GitHub review thread in a single GraphQL request.
/// GraphQL mutation fields execute serially, so a reply failure prevents the
/// resolve field from running. The reply is bounded again at the provider edge.
pub fn resolve_review_thread(
    loc: &GitLoc,
    thread_id: &str,
    bounded_reply: &str,
) -> Result<(), GhError> {
    resolve_review_thread_for(loc, thread_id, bounded_reply, false)
}

fn resolve_review_thread_for(
    loc: &GitLoc,
    thread_id: &str,
    bounded_reply: &str,
    enterprise: bool,
) -> Result<(), GhError> {
    let reply: String = bounded_reply
        .chars()
        .filter(|character| !matches!(*character as u32, 0x00..=0x08 | 0x0b..=0x1f | 0x7f..=0x9f))
        .take(MAX_REVIEW_RESOLVE_REPLY_CHARS)
        .collect();
    let query_arg = format!("query={THREAD_REPLY_RESOLVE_MUTATION}");
    let id_arg = format!("threadId={thread_id}");
    let body_arg = format!("body={reply}");
    gh_api_out(
        loc,
        &["graphql", "-f", &query_arg, "-f", &id_arg, "-f", &body_arg],
        enterprise,
    )
    .map(|_| ())
}

/// Post an inline review comment on a specific new-side line via the REST API
/// (`gh api POST …/pulls/{n}/comments`). `commit_id` is the PR head SHA
/// ([`PrStatus::head_ref_oid`]).
#[allow(clippy::too_many_arguments)]
pub fn add_line_comment(
    loc: &GitLoc,
    owner: &str,
    repo: &str,
    number: u64,
    commit_id: &str,
    path: &str,
    line: u64,
    body: &str,
) -> Result<(), GhError> {
    add_line_comment_for(loc, owner, repo, number, commit_id, path, line, body, false)
}

#[allow(clippy::too_many_arguments)]
fn add_line_comment_for(
    loc: &GitLoc,
    owner: &str,
    repo: &str,
    number: u64,
    commit_id: &str,
    path: &str,
    line: u64,
    body: &str,
    enterprise: bool,
) -> Result<(), GhError> {
    let endpoint = format!("repos/{owner}/{repo}/pulls/{number}/comments");
    let body_arg = format!("body={body}");
    let commit_arg = format!("commit_id={commit_id}");
    let path_arg = format!("path={path}");
    let line_arg = format!("line={line}");
    gh_api_out(
        loc,
        &[
            "-X",
            "POST",
            &endpoint,
            "-f",
            &body_arg,
            "-f",
            &commit_arg,
            "-f",
            &path_arg,
            "-F",
            &line_arg,
            "-f",
            "side=RIGHT",
        ],
        enterprise,
    )
    .map(|_| ())
}

fn run_list_args(branch: &str) -> Vec<String> {
    vec![
        "run".into(),
        "list".into(),
        "--branch".into(),
        branch.into(),
        "--json".into(),
        "databaseId,conclusion,headSha".into(),
        "--limit".into(),
        "20".into(),
    ]
}

fn failed_run_ids(json: &str, expected_head: &str) -> Result<Vec<u64>, GhError> {
    #[derive(Deserialize)]
    struct Run {
        #[serde(rename = "databaseId")]
        database_id: u64,
        conclusion: Option<String>,
        #[serde(rename = "headSha")]
        head_sha: Option<String>,
    }

    let runs: Vec<Run> = serde_json::from_str(json)
        .map_err(|error| GhError::Other(format!("could not parse workflow runs: {error}")))?;
    Ok(runs
        .into_iter()
        .filter(|run| {
            run.head_sha.as_deref() == Some(expected_head)
                && matches!(
                    run.conclusion
                        .as_deref()
                        .map(|value| value.to_uppercase())
                        .as_deref(),
                    Some("FAILURE")
                        | Some("TIMED_OUT")
                        | Some("CANCELLED")
                        | Some("STARTUP_FAILURE")
                )
        })
        .map(|run| run.database_id)
        .collect())
}

fn rerun_args(id: u64) -> Vec<String> {
    vec![
        "run".into(),
        "rerun".into(),
        id.to_string(),
        "--failed".into(),
    ]
}

/// Re-run failed workflow runs pinned to the PR's current head commit. A total
/// rerun failure is returned as an error; partial success returns its count.
/// `target` is the PR selector from [`pr_target`]: a number, plus `--repo
/// <scope>` for the current-branch PR, which then also scopes the run calls.
fn rerun_failed_for_pr<F, R>(target: &[String], mut output: F, mut rerun: R) -> Result<u32, GhError>
where
    F: FnMut(&[&str]) -> Result<String, GhError>,
    R: FnMut(&[&str]) -> Result<(), GhError>,
{
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct PrHead {
        head_ref_name: String,
        head_ref_oid: String,
    }

    let repo: Vec<String> = target
        .iter()
        .position(|arg| arg == "--repo")
        .map(|index| target[index..].to_vec())
        .unwrap_or_default();
    let pr_args = pr_cmd("view", target, &["--json", "headRefName,headRefOid"]);
    let pr_refs: Vec<&str> = pr_args.iter().map(String::as_str).collect();
    let pr_json = output(&pr_refs)?;
    let pr_head: PrHead = serde_json::from_str(&pr_json)
        .map_err(|error| GhError::Other(format!("could not parse PR head: {error}")))?;
    if pr_head.head_ref_name.trim().is_empty() || pr_head.head_ref_oid.trim().is_empty() {
        return Err(GhError::Other("PR has an empty head branch or SHA".into()));
    }

    let mut list_args = run_list_args(&pr_head.head_ref_name);
    list_args.extend(repo.iter().cloned());
    let list_refs: Vec<&str> = list_args.iter().map(String::as_str).collect();
    let run_json = output(&list_refs)?;
    let ids = failed_run_ids(&run_json, &pr_head.head_ref_oid)?;
    let mut count = 0;
    let mut first_error: Option<GhError> = None;
    for id in ids {
        let mut args = rerun_args(id);
        args.extend(repo.iter().cloned());
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        match rerun(&refs) {
            Ok(()) => count += 1,
            Err(error) if first_error.is_none() => first_error = Some(error),
            Err(_) => {}
        }
    }
    if count == 0
        && let Some(error) = first_error
    {
        return Err(error);
    }
    Ok(count)
}

#[cfg(test)]
fn rerun_failed_for_number<F, R>(number: u64, output: F, rerun: R) -> Result<u32, GhError>
where
    F: FnMut(&[&str]) -> Result<String, GhError>,
    R: FnMut(&[&str]) -> Result<(), GhError>,
{
    rerun_failed_for_pr(&[number.to_string()], output, rerun)
}

// ---------------------------------------------------------------------------
// The `gh` CLI as a Forge
// ---------------------------------------------------------------------------

use crate::forge::{
    CreateIssueOpts, Forge, ForgeCaps, ForgeIssue, LineComment, Mention, PrRef, PrRole, RepoRef,
};
use crate::seam::{Availability, Probe, ProbeReport};

/// GitHub (or GitHub Enterprise) through the user's `gh` CLI: reuses its
/// auth (keyring, enterprise hosts) and runs with `cwd = worktree`, locally or
/// over ssh. The permanent fallback layer under `GithubNative`.
#[derive(Debug, Clone, Default)]
pub struct GithubCli {
    /// `"ghe"` for an enterprise entry, else `"github"`.
    pub enterprise: bool,
}

impl GithubCli {
    pub fn new() -> Self {
        Self::default()
    }
}

#[path = "github_authorship.rs"]
mod authorship_transport;

impl Probe for GithubCli {
    fn probe(&self) -> ProbeReport {
        let availability = match crate::util::which_path("gh") {
            Some(_) => Availability::Ready,
            None => Availability::Unavailable("`gh` not found on PATH".into()),
        };
        ProbeReport::new("forge", self.id(), availability)
            .with_caps(&self.caps())
            .note("GitHub via `gh` (reuses `gh auth`)")
    }
}

const ISSUE_FIELDS: &str = "number,title,body,state,url,author,createdAt,updatedAt";

impl Forge for GithubCli {
    fn id(&self) -> &'static str {
        if self.enterprise { "ghe" } else { "github" }
    }
    fn caps(&self) -> ForgeCaps {
        ForgeCaps::ALL
    }
    fn repo_ref(&self, loc: &GitLoc) -> Option<RepoRef> {
        origin_nwo(loc)
            .and_then(|nwo| {
                nwo.split_once('/')
                    .map(|(o, r)| (o.to_string(), r.to_string()))
            })
            .map(|(owner, repo)| RepoRef { owner, repo })
    }
    fn pr_status(&self, loc: &GitLoc, pr: PrRef) -> Result<PrStatus, GhError> {
        pr_status_raw(loc, pr.number())
    }
    fn pr_list(&self, loc: &GitLoc, limit: usize) -> Result<Vec<PrHeader>, GhError> {
        pr_list(loc, limit)
    }
    fn pr_state_for_branch(&self, loc: &GitLoc, branch: &str) -> Result<Option<String>, GhError> {
        Ok(crate::github::pr_state_for_branch(loc, branch))
    }
    fn search_prs(
        &self,
        loc: &GitLoc,
        role: PrRole,
        repo: Option<&str>,
        limit: usize,
    ) -> Result<Vec<PrSearchRow>, GhError> {
        let flag = match role {
            PrRole::ReviewRequested => "--review-requested=@me",
            PrRole::Author => "--author=@me",
        };
        search_prs(loc, flag, repo, limit)
    }
    fn review_threads(
        &self,
        loc: &GitLoc,
        repo: &RepoRef,
        number: u64,
    ) -> Result<Vec<ReviewThreadRow>, GhError> {
        review_threads_for(loc, &repo.owner, &repo.repo, number, self.enterprise)
    }
    fn conversation(
        &self,
        loc: &GitLoc,
        repo: &RepoRef,
        number: u64,
    ) -> Result<PrConversation, GhError> {
        conversation_for(loc, &repo.owner, &repo.repo, number, self.enterprise)
    }
    fn reviews_json(&self, loc: &GitLoc) -> Result<String, GhError> {
        reviews(loc)
    }
    fn pr_diff(&self, loc: &GitLoc, pr: PrRef) -> Result<PrDiff, GhError> {
        match pr {
            PrRef::Current => pr_diff(loc),
            PrRef::Number(n) => {
                let raw = gh_out(loc, &["pr", "diff", &n.to_string()])?;
                Ok(parse_unified_diff(&raw))
            }
        }
    }
    fn pr_diff_raw(&self, loc: &GitLoc, pr: PrRef) -> Result<String, GhError> {
        match pr {
            PrRef::Current => gh_out_owned(loc, &pr_cmd("diff", &current_pr_target(loc)?, &[])),
            PrRef::Number(n) => gh_out(loc, &["pr", "diff", &n.to_string()]),
        }
    }
    fn create_pr(&self, loc: &GitLoc, opts: &CreateOpts) -> Result<String, GhError> {
        create_pr(loc, opts)
    }
    fn merge_pr(
        &self,
        loc: &GitLoc,
        pr: PrRef,
        method: MergeMethod,
        delete_branch: bool,
        expected_head: Option<&str>,
        auto: bool,
    ) -> Result<(), GhError> {
        let branch = match pr {
            PrRef::Current => Some(checkout_scope(loc)?.branch),
            PrRef::Number(_) => None,
        };
        let target = pr_target(loc, pr)?;
        gh_run_owned(
            loc,
            &merge_args(&target, method, delete_branch, expected_head, auto),
        )
        .map(|()| {
            if branch.is_some() {
                cleanup_current_branch_after_merge(loc, &target, delete_branch, auto);
            }
        })
    }
    fn set_draft(&self, loc: &GitLoc, pr: PrRef, draft: bool) -> Result<(), GhError> {
        let target = pr_target(loc, pr)?;
        gh_run_owned(loc, &ready_args(&target, draft))
    }
    fn set_auto_merge(
        &self,
        loc: &GitLoc,
        pr: PrRef,
        enable: bool,
        method: MergeMethod,
    ) -> Result<(), GhError> {
        let target = pr_target(loc, pr)?;
        gh_run_owned(loc, &auto_merge_args(&target, enable, method))
    }
    fn comment(&self, loc: &GitLoc, pr: PrRef, body: &str) -> Result<(), GhError> {
        let target = pr_target(loc, pr)?;
        gh_run_owned(loc, &pr_cmd("comment", &target, &["--body", body]))
    }
    fn submit_review(
        &self,
        loc: &GitLoc,
        pr: PrRef,
        state: ReviewState,
        body: Option<&str>,
        expected_head: Option<&str>,
    ) -> Result<(), GhError> {
        match (pr, expected_head) {
            (PrRef::Current, Some(_)) => Err(GhError::Unsupported("submit_review expected head")),
            (PrRef::Current, None) => submit_review(loc, state, body),
            (PrRef::Number(number), Some(head)) => {
                let identity = origin_identity(loc)?;
                if identity.host.eq_ignore_ascii_case("github.com") == self.enterprise {
                    return Err(GhError::NotConfigured(
                        "origin authority does not match the selected GitHub forge".into(),
                    ));
                }
                let repo = self.repo_ref(loc).ok_or_else(|| {
                    GhError::Other(
                        "could not resolve the PR's repository; nothing was submitted".into(),
                    )
                })?;
                let host = Some(identity.host.as_str());
                let args = review_api_args(&repo, host, number, head, state, body)?;
                let args = args.iter().map(String::as_str).collect::<Vec<_>>();
                gh_run(loc, &args)
            }
            (PrRef::Number(n), None) => {
                // Trim like the current-PR path: a blank body must fail here
                // with the clear error, not later with gh's raw rejection.
                let body = review_body(state, body)?;
                gh_run_owned(loc, &review_args(&[n.to_string()], state, body))
            }
        }
    }
    fn reply_thread(&self, loc: &GitLoc, thread_id: &str, body: &str) -> Result<(), GhError> {
        reply_to_thread_for(loc, thread_id, body, self.enterprise)
    }
    fn resolve_review_thread(
        &self,
        loc: &GitLoc,
        thread_id: &str,
        bounded_reply: &str,
    ) -> Result<(), GhError> {
        resolve_review_thread_for(loc, thread_id, bounded_reply, self.enterprise)
    }
    fn add_line_comment(&self, loc: &GitLoc, c: LineComment<'_>) -> Result<(), GhError> {
        add_line_comment_for(
            loc,
            &c.repo.owner,
            &c.repo.repo,
            c.number,
            c.commit_id,
            c.path,
            c.line,
            c.body,
            self.enterprise,
        )
    }
    fn rerun_failed(&self, loc: &GitLoc, pr: PrRef) -> Result<u32, GhError> {
        let target = pr_target(loc, pr)?;
        rerun_failed_for_pr(&target, |args| gh_out(loc, args), |args| gh_run(loc, args))
    }
    fn issue_rows(&self, loc: &GitLoc, limit: usize) -> Result<Vec<IssueRow>, GhError> {
        issue_list(loc, limit)
    }
    fn issue_list(&self, loc: &GitLoc, state: &str) -> Result<Vec<ForgeIssue>, GhError> {
        let json = gh_out(
            loc,
            &["issue", "list", "--json", ISSUE_FIELDS, "--state", state],
        )?;
        serde_json::from_str(&json).map_err(|e| GhError::Other(format!("parse error: {e}")))
    }
    fn issue_get(&self, loc: &GitLoc, number: u64) -> Result<ForgeIssue, GhError> {
        let json = gh_out(
            loc,
            &["issue", "view", &number.to_string(), "--json", ISSUE_FIELDS],
        )?;
        serde_json::from_str(&json).map_err(|e| GhError::Other(format!("parse error: {e}")))
    }
    fn issue_create(&self, loc: &GitLoc, opts: &CreateIssueOpts) -> Result<ForgeIssue, GhError> {
        let url = gh_out_owned(loc, &issue_create_args(opts))?;
        // `gh issue create` prints the new issue's URL.
        let number = url
            .rsplit('/')
            .next()
            .and_then(|n| n.parse::<u64>().ok())
            .ok_or_else(|| GhError::Other(format!("unexpected issue URL: {url}")))?;
        self.issue_get(loc, number)
    }
    fn issue_comment(&self, loc: &GitLoc, number: u64, body: &str) -> Result<(), GhError> {
        gh_run(
            loc,
            &["issue", "comment", &number.to_string(), "--body", body],
        )
    }
    fn mentions_ready(&self, loc: &GitLoc) -> bool {
        api_args(loc, &["notifications"], self.enterprise).is_ok()
    }
    fn mentions(&self, loc: &GitLoc, repo: &RepoRef) -> Result<Vec<Mention>, GhError> {
        let json = fetch_gh_notifications_for(loc, self.enterprise)?;
        parse_mention_notifications(&json, &repo.nwo())
    }
    fn open_in_browser(&self, loc: &GitLoc, branch: Option<&str>) -> Result<(), GhError> {
        match branch {
            Some(b) => open_pr_for_branch(loc, b),
            None => open_pr(loc),
        }
    }
    fn whoami(&self, loc: &GitLoc) -> Result<String, GhError> {
        whoami_with_timeout(loc, WHOAMI_TIMEOUT)
    }

    fn pr_authorship(
        &self,
        loc: &GitLoc,
        number: u64,
    ) -> Result<crate::forge::authorship::PrAuthorship, GhError> {
        authorship_transport::fetch(loc, self.id(), number)
    }
}

/// `gh issue create` argv. Each label gets its own `--label` flag: gh parses
/// every flag value as one CSV record (pflag `StringSlice`), so a label
/// containing a comma, quote or newline is CSV-quoted to stay one label.
fn issue_create_args(opts: &CreateIssueOpts) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "issue".into(),
        "create".into(),
        "--title".into(),
        opts.title.clone(),
    ];
    if let Some(body) = &opts.body {
        args.push("--body".into());
        args.push(body.clone());
    }
    for label in &opts.labels {
        args.push("--label".into());
        args.push(csv_field(label));
    }
    args
}

/// One CSV field as Go's `encoding/csv` reads it: quoted (with `"` doubled)
/// when it holds a separator, quote or line break, else verbatim.
fn csv_field(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_owned()
    }
}

fn merge_args(
    target: &[String],
    method: MergeMethod,
    delete_branch: bool,
    expected_head: Option<&str>,
    auto: bool,
) -> Vec<String> {
    let mut args = pr_cmd("merge", target, &[]);
    args.push(method.flag().into());
    if delete_branch {
        args.push("--delete-branch".into());
    }
    if let Some(head) = expected_head {
        args.push("--match-head-commit".to_owned());
        args.push(head.to_owned());
    }
    if auto {
        args.push("--auto".into());
    }
    args
}

fn review_api_args(
    repo: &RepoRef,
    host: Option<&str>,
    number: u64,
    head: &str,
    state: ReviewState,
    body: Option<&str>,
) -> Result<Vec<String>, GhError> {
    if !matches!(head.len(), 40 | 64) || !head.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(GhError::Other("PR head is not a valid commit id".into()));
    }
    if number == 0 {
        return Err(GhError::Other("PR number must be greater than zero".into()));
    }
    if !matches!(state, ReviewState::Approve) && body.is_none() {
        return Err(GhError::Other(
            "a body is required for request-changes / comment reviews".into(),
        ));
    }

    let mut args = vec!["api".into()];
    if let Some(host) = host {
        args.extend(["--hostname".into(), host.to_owned()]);
    }
    args.extend([
        "-X".into(),
        "POST".into(),
        format!("repos/{}/{}/pulls/{number}/reviews", repo.owner, repo.repo),
        "-f".into(),
        format!("commit_id={head}"),
        "-f".into(),
        format!("event={}", state.api_event()),
    ]);
    if let Some(body) = body {
        args.push("-f".into());
        args.push(format!("body={body}"));
    }
    Ok(args)
}
#[cfg(test)]
mod numbered_rerun_tests {
    use super::GhError;
    use super::{
        failed_run_ids, rerun_args, rerun_failed_for_number, rerun_failed_for_pr, run_list_args,
    };

    #[test]
    fn numbered_rerun_uses_pr_branch_and_only_matching_head_runs() {
        let mut commands = Vec::<Vec<String>>::new();
        let mut reruns = Vec::<Vec<String>>::new();
        let count = rerun_failed_for_number(
            42,
            |args| {
                commands.push(args.iter().map(|arg| (*arg).to_owned()).collect());
                if args.first() == Some(&"pr") {
                    Ok(r#"{"headRefName":"feature/pr-42","headRefOid":"abc123"}"#.into())
                } else {
                    Ok(r#"[
                        {"databaseId":1,"conclusion":"FAILURE","headSha":"abc123"},
                        {"databaseId":2,"conclusion":"TIMED_OUT","headSha":"other"},
                        {"databaseId":3,"conclusion":"SUCCESS","headSha":"abc123"}
                    ]"#
                    .into())
                }
            },
            |args| {
                reruns.push(args.iter().map(|arg| (*arg).to_owned()).collect());
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(count, 1);
        assert_eq!(
            commands,
            vec![
                ["pr", "view", "42", "--json", "headRefName,headRefOid"]
                    .map(str::to_owned)
                    .to_vec(),
                run_list_args("feature/pr-42"),
            ]
        );
        assert_eq!(reruns, vec![rerun_args(1)]);
        assert!(!commands.iter().flatten().any(|arg| arg == "rev-parse"));
    }

    #[test]
    fn numbered_rerun_rejects_missing_head_proof_and_malformed_runs() {
        let error = rerun_failed_for_number(
            42,
            |_| Ok(r#"{"headRefName":"","headRefOid":"abc123"}"#.into()),
            |_| panic!("must not rerun without a proven PR head"),
        );
        assert!(error.is_err());
        assert!(failed_run_ids("not-json", "abc123").is_err());
    }

    #[test]
    fn numbered_rerun_propagates_pr_lookup_failure_without_listing_runs() {
        let error = rerun_failed_for_number(
            42,
            |_| Err(GhError::Other("lookup failed".into())),
            |_| panic!("must not rerun after lookup failure"),
        );
        assert!(error.is_err());
    }

    #[test]
    fn current_rerun_resolves_the_current_pr_head_and_reruns_only_its_failed_runs() {
        let mut commands = Vec::<Vec<String>>::new();
        let mut reruns = Vec::<Vec<String>>::new();
        let target = ["42", "--repo", "github.com/org/base"].map(str::to_owned);
        let count = rerun_failed_for_pr(
            &target,
            |args| {
                commands.push(args.iter().map(|arg| (*arg).to_owned()).collect());
                if args.first() == Some(&"pr") {
                    Ok(r#"{"headRefName":"feature/pr-42","headRefOid":"abc123"}"#.into())
                } else {
                    Ok(r#"[
                        {"databaseId":1,"conclusion":"FAILURE","headSha":"abc123"},
                        {"databaseId":2,"conclusion":"TIMED_OUT","headSha":"other"},
                        {"databaseId":3,"conclusion":"SUCCESS","headSha":"abc123"}
                    ]"#
                    .into())
                }
            },
            |args| {
                reruns.push(args.iter().map(|arg| (*arg).to_owned()).collect());
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(count, 1);
        assert_eq!(
            commands,
            vec![
                [
                    "pr",
                    "view",
                    "42",
                    "--repo",
                    "github.com/org/base",
                    "--json",
                    "headRefName,headRefOid"
                ]
                .map(str::to_owned)
                .to_vec(),
                [run_list_args("feature/pr-42"), target[1..].to_vec()].concat(),
            ]
        );
        assert_eq!(reruns, vec![[rerun_args(1), target[1..].to_vec()].concat()]);
        assert!(!commands.iter().flatten().any(|arg| arg == "rev-parse"));
    }

    #[test]
    fn current_rerun_propagates_pr_lookup_failure_without_listing_runs() {
        let mut output_calls = 0;
        let error = rerun_failed_for_pr(
            &["42".to_owned()],
            |_| {
                output_calls += 1;
                Err(GhError::NoPr)
            },
            |_| panic!("must not rerun after PR lookup failure"),
        );

        assert_eq!(error, Err(GhError::NoPr));
        assert_eq!(output_calls, 1);
    }

    #[test]
    fn rerun_reports_the_first_error_when_every_rerun_fails() {
        let mut rerun_calls = 0;
        let result = rerun_failed_for_pr(
            &["42".to_owned()],
            |args| {
                if args.first() == Some(&"pr") {
                    Ok(r#"{"headRefName":"feature/pr-42","headRefOid":"abc123"}"#.into())
                } else {
                    Ok(r#"[
                        {"databaseId":1,"conclusion":"FAILURE","headSha":"abc123"},
                        {"databaseId":2,"conclusion":"FAILURE","headSha":"abc123"}
                    ]"#
                    .into())
                }
            },
            |_| {
                rerun_calls += 1;
                if rerun_calls == 1 {
                    Err(GhError::RateLimited)
                } else {
                    Err(GhError::Offline)
                }
            },
        );

        assert_eq!(result, Err(GhError::RateLimited));
        assert_eq!(rerun_calls, 2);
    }

    #[test]
    fn rerun_counts_partial_success() {
        let mut rerun_calls = 0;
        let result = rerun_failed_for_pr(
            &["42".to_owned()],
            |args| {
                if args.first() == Some(&"pr") {
                    Ok(r#"{"headRefName":"feature/pr-42","headRefOid":"abc123"}"#.into())
                } else {
                    Ok(r#"[
                        {"databaseId":1,"conclusion":"FAILURE","headSha":"abc123"},
                        {"databaseId":2,"conclusion":"FAILURE","headSha":"abc123"}
                    ]"#
                    .into())
                }
            },
            |_| {
                rerun_calls += 1;
                if rerun_calls == 1 {
                    Err(GhError::Offline)
                } else {
                    Ok(())
                }
            },
        );

        assert_eq!(result, Ok(1));
        assert_eq!(rerun_calls, 2);
    }

    #[test]
    fn current_rerun_rejects_a_malformed_run_list() {
        let mut commands = Vec::<Vec<String>>::new();
        let result = rerun_failed_for_pr(
            &["42".to_owned()],
            |args| {
                commands.push(args.iter().map(|arg| (*arg).to_owned()).collect());
                if args.first() == Some(&"pr") {
                    Ok(r#"{"headRefName":"feature/pr-42","headRefOid":"abc123"}"#.into())
                } else {
                    Ok("not-json".into())
                }
            },
            |_| panic!("must not rerun malformed workflow runs"),
        );

        assert!(result.is_err());
        assert_eq!(commands.len(), 2);
    }
}

#[cfg(test)]
mod merge_args_tests {
    use super::merge_args;
    use crate::forge::model::MergeMethod;

    #[test]
    fn merge_args_carry_match_head_commit() {
        assert_eq!(
            merge_args(
                &["42".to_owned()],
                MergeMethod::Squash,
                true,
                Some("deadbeef"),
                true,
            ),
            vec![
                "pr".to_owned(),
                "merge".to_owned(),
                "42".to_owned(),
                "--squash".to_owned(),
                "--delete-branch".to_owned(),
                "--match-head-commit".to_owned(),
                "deadbeef".to_owned(),
                "--auto".to_owned(),
            ]
        );
        assert_eq!(
            merge_args(&["42".to_owned()], MergeMethod::Squash, true, None, true),
            vec![
                "pr".to_owned(),
                "merge".to_owned(),
                "42".to_owned(),
                "--squash".to_owned(),
                "--delete-branch".to_owned(),
                "--auto".to_owned(),
            ]
        );
    }
}

#[cfg(test)]
mod review_args_tests {
    use super::{GithubCli, review_api_args};
    use crate::forge::Forge;
    use crate::forge::model::ReviewState;
    use crate::forge::{ForgeError, RepoRef};
    use crate::remote::GitLoc;
    use std::path::PathBuf;

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn pinned_review_posts_commit_id_and_mapped_event() {
        let repo = RepoRef {
            owner: "o".into(),
            repo: "r".into(),
        };
        for (host, state, body, event) in [
            (Some("github.com"), ReviewState::Approve, None, "APPROVE"),
            (
                Some("github.com"),
                ReviewState::Approve,
                Some("looks good"),
                "APPROVE",
            ),
            (
                Some("github.com"),
                ReviewState::RequestChanges,
                Some("please revise"),
                "REQUEST_CHANGES",
            ),
            (
                Some("github.com"),
                ReviewState::Comment,
                Some("note"),
                "COMMENT",
            ),
            (Some("ghe.example"), ReviewState::Approve, None, "APPROVE"),
        ] {
            let mut expected = vec!["api".to_owned()];
            if let Some(host) = host {
                expected.extend(["--hostname".to_owned(), host.to_owned()]);
            }
            expected.extend([
                "-X".to_owned(),
                "POST".to_owned(),
                "repos/o/r/pulls/7/reviews".to_owned(),
                "-f".to_owned(),
                format!("commit_id={HEAD}"),
                "-f".to_owned(),
                format!("event={event}"),
            ]);
            if let Some(body) = body {
                expected.push("-f".to_owned());
                expected.push(format!("body={body}"));
            }
            assert_eq!(
                review_api_args(&repo, host, 7, HEAD, state, body).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn pinned_review_refuses_a_malformed_head_or_missing_body() {
        let repo = RepoRef {
            owner: "o".into(),
            repo: "r".into(),
        };
        for head in ["", "1234567", "0123456789abcdef0123456789abcdef0123456g"] {
            assert!(matches!(
                review_api_args(
                    &repo,
                    Some("github.com"),
                    7,
                    head,
                    ReviewState::Approve,
                    None
                ),
                Err(ForgeError::Other(_))
            ));
        }
        assert!(matches!(
            review_api_args(
                &repo,
                Some("github.com"),
                0,
                HEAD,
                ReviewState::Approve,
                None
            ),
            Err(ForgeError::Other(_))
        ));
        assert!(matches!(
            review_api_args(
                &repo,
                Some("github.com"),
                7,
                HEAD,
                ReviewState::Comment,
                None
            ),
            Err(ForgeError::Other(_))
        ));
        assert!(
            review_api_args(
                &repo,
                Some("github.com"),
                7,
                HEAD,
                ReviewState::Comment,
                Some("   ")
            )
            .is_ok()
        );
    }

    #[test]
    fn current_pr_with_expected_head_is_unsupported() {
        let forge = GithubCli::new();
        let loc = GitLoc::Local(PathBuf::from("/nonexistent"));
        assert!(matches!(
            forge.submit_review(
                &loc,
                crate::forge::PrRef::Current,
                ReviewState::Approve,
                None,
                Some(HEAD)
            ),
            Err(ForgeError::Unsupported("submit_review expected head"))
        ));
    }
}

/// HUNT-core-53 follow-ups (THE-3381): current-PR verbs must name the verified
/// PR and repository, issue labels must survive commas, and a blank numbered
/// review body must fail with the clear guard error.
#[cfg(test)]
mod current_pr_target_tests {
    use super::GhError;
    use crate::forge::model::{MergeMethod, ReviewState};
    use crate::forge::{CreateIssueOpts, Forge, PrRef, RepoRef};
    use crate::github::GithubCli;
    use crate::remote::GitLoc;
    use std::path::{Path, PathBuf};

    /// A fake `gh` that logs each call as `arg|arg|...|` and answers the
    /// branch lookup with `$FAKE_GH_ROWS`.
    const FAKE_GH: &str = r#"#!/bin/sh
for arg in "$@"; do printf '%s|' "$arg" >> "$FAKE_GH_LOG"; done
printf '\n' >> "$FAKE_GH_LOG"
case "$1 $2" in
  "pr list") printf '%s\n' "$FAKE_GH_ROWS" ;;
  "api graphql") cat "$FAKE_GH_CONVERSATION_FILE" ;;
  "pr view") state=$(cat "$FAKE_GH_STATE_FILE"); printf '%s\n' "{\"number\":42,\"title\":\"t\",\"state\":\"$state\",\"url\":\"https://github.com/org/base/pull/42\",\"headRefName\":\"feature\",\"headRefOid\":\"abc123\",\"baseRefName\":\"main\"}" ;;
  "run list") printf '%s\n' '[{"databaseId":7,"conclusion":"FAILURE","headSha":"abc123"}]' ;;
  "issue create") printf '%s\n' 'https://github.com/org/base/issues/9' ;;
  "issue view") printf '%s\n' '{"number":9,"title":"t","state":"OPEN","url":"https://github.com/org/base/issues/9"}' ;;
esac
"#;
    const ROWS_42: &str = r#"[{"number":42,"state":"OPEN","headRefName":"feature","headRepository":{"nameWithOwner":"org/base"}}]"#;

    struct Fixture {
        // Dropped first: restores PATH while `bin` still exists.
        _env: crate::testenv::EnvGuard,
        _repo: tempfile::TempDir,
        bin: tempfile::TempDir,
        loc: GitLoc,
    }

    impl Fixture {
        fn log(&self) -> PathBuf {
            self.bin.path().join("calls")
        }
        fn clear_log(&self) {
            if self.log().exists() {
                std::fs::remove_file(self.log()).unwrap();
            }
        }
        fn set_pr_state(&self, state: &str) {
            std::fs::write(self.bin.path().join("pr-state"), state).unwrap();
        }
        fn set_conversation(&self, json: &str) {
            std::fs::write(self.bin.path().join("conversation.json"), json).unwrap();
        }
        fn calls(&self) -> Vec<String> {
            std::fs::read_to_string(self.log())
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = crate::util::git_cmd(dir)
            .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed: {status}");
    }

    /// A worktree on branch `feature` whose upstream auto-tracks
    /// `origin/main` -- the config that sends a bare `gh pr <verb>` to main's
    /// PR instead of this branch's. The branch lookup answers `rows`.
    ///
    /// The env guard is taken before the fixture runs `git`: another test
    /// points PATH at an empty directory while it holds the same lock.
    fn fixture(rows: &str) -> Option<Fixture> {
        let repo = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let gh = bin.path().join("gh");
        std::fs::write(&gh, FAKE_GH).unwrap();
        if crate::fsperm::make_executable_for_test(&gh).is_err() {
            return None;
        }
        // Read the ambient PATH under the lock: unlocked, it can catch
        // another test's temporary value.
        let old_path = {
            let _lock = crate::testenv::ENV_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::env::var_os("PATH").unwrap_or_default()
        };
        let path = format!("{}:{}", bin.path().display(), old_path.to_string_lossy());
        let log = bin.path().join("calls").to_string_lossy().into_owned();
        let state_file = bin.path().join("pr-state");
        std::fs::write(&state_file, "OPEN").unwrap();
        let state_file = state_file.to_string_lossy().into_owned();
        let conversation_file = bin.path().join("conversation.json");
        std::fs::write(&conversation_file, "{}").unwrap();
        let conversation_file = conversation_file.to_string_lossy().into_owned();
        let env = crate::testenv::EnvGuard::set(&[
            ("PATH", &path),
            ("FAKE_GH_LOG", &log),
            ("FAKE_GH_ROWS", rows),
            ("FAKE_GH_STATE_FILE", &state_file),
            ("FAKE_GH_CONVERSATION_FILE", &conversation_file),
            ("GH_HOST", "enterprise.example.invalid"),
        ]);
        let dir = repo.path();
        git(dir, &["init", "-q"]);
        git(dir, &["config", "user.name", "scope-test"]);
        git(dir, &["config", "user.email", "scope@example.invalid"]);
        std::fs::write(dir.join("README"), "scope\n").unwrap();
        git(dir, &["add", "README"]);
        git(dir, &["commit", "-qm", "scope"]);
        git(dir, &["branch", "-M", "main"]);
        git(dir, &["branch", "feature"]);
        git(dir, &["checkout", "-q", "feature"]);
        git(
            dir,
            &["remote", "add", "origin", "https://github.com/org/base.git"],
        );
        git(dir, &["config", "branch.feature.remote", "origin"]);
        git(dir, &["config", "branch.feature.merge", "refs/heads/main"]);
        let loc = GitLoc::Local(dir.to_path_buf());
        Some(Fixture {
            _env: env,
            _repo: repo,
            bin,
            loc,
        })
    }

    /// Every current-PR verb, through the Forge trait and the free helpers.
    type Verb = Box<dyn Fn(&GitLoc) -> Result<(), GhError>>;

    fn current_pr_verbs() -> Vec<(&'static str, Verb)> {
        let f = GithubCli::new();
        vec![
            ("forge merge_pr", {
                let f = f.clone();
                Box::new(move |l: &GitLoc| {
                    f.merge_pr(l, PrRef::Current, MergeMethod::Squash, true, None, false)
                })
            }),
            ("forge set_draft", {
                let f = f.clone();
                Box::new(move |l: &GitLoc| f.set_draft(l, PrRef::Current, true))
            }),
            ("forge set_auto_merge", {
                let f = f.clone();
                Box::new(move |l: &GitLoc| {
                    f.set_auto_merge(l, PrRef::Current, true, MergeMethod::Rebase)
                })
            }),
            ("forge comment", {
                let f = f.clone();
                Box::new(move |l: &GitLoc| f.comment(l, PrRef::Current, "hi"))
            }),
            ("forge submit_review", {
                let f = f.clone();
                Box::new(move |l: &GitLoc| {
                    f.submit_review(l, PrRef::Current, ReviewState::Comment, Some("hi"), None)
                })
            }),
            ("forge rerun_failed", {
                let f = f.clone();
                Box::new(move |l: &GitLoc| f.rerun_failed(l, PrRef::Current).map(drop))
            }),
            ("forge pr_diff_raw", {
                let f = f.clone();
                Box::new(move |l: &GitLoc| f.pr_diff_raw(l, PrRef::Current).map(drop))
            }),
            ("forge pr_diff", {
                let f = f.clone();
                Box::new(move |l: &GitLoc| f.pr_diff(l, PrRef::Current).map(drop))
            }),
            ("forge reviews_json", {
                let f = f.clone();
                Box::new(move |l: &GitLoc| f.reviews_json(l).map(drop))
            }),
            ("forge open_in_browser", {
                Box::new(move |l: &GitLoc| f.open_in_browser(l, None))
            }),
            (
                "approve_pr",
                Box::new(|l: &GitLoc| super::approve_pr(l, None)),
            ),
            (
                "merge_pr",
                Box::new(|l: &GitLoc| super::merge_pr(l, MergeMethod::Merge, false, false)),
            ),
            (
                "set_draft_pr",
                Box::new(|l: &GitLoc| super::set_draft_pr(l, false)),
            ),
            (
                "set_auto_merge",
                Box::new(|l: &GitLoc| super::set_auto_merge(l, false)),
            ),
            (
                "comment_pr",
                Box::new(|l: &GitLoc| super::comment_pr(l, "hi")),
            ),
            (
                "submit_review",
                Box::new(|l: &GitLoc| super::submit_review(l, ReviewState::Approve, None)),
            ),
        ]
    }

    #[test]
    fn current_pr_verbs_name_the_verified_number_and_repo() {
        let Some(fx) = fixture(ROWS_42) else { return };
        for (name, verb) in current_pr_verbs() {
            fx.clear_log();
            verb(&fx.loc).unwrap_or_else(|e| panic!("{name}: {e:?}"));
            let calls = fx.calls();
            let acting: Vec<&String> = calls
                .iter()
                .filter(|call| !call.starts_with("pr|list|"))
                .collect();
            assert!(!acting.is_empty(), "{name}: no gh call ran: {calls:?}");
            for call in acting {
                assert!(
                    call.contains("|--repo|github.com/org/base|"),
                    "{name}: call is not repo-scoped: {call}"
                );
                if call.starts_with("pr|") {
                    let verb = call.split('|').nth(1).unwrap();
                    assert!(
                        call.starts_with(&format!("pr|{verb}|42|")),
                        "{name}: call does not name PR 42: {call}"
                    );
                }
            }
        }
    }

    #[test]
    fn current_pr_verbs_act_on_nothing_when_the_branch_has_no_pr() {
        let Some(fx) = fixture("[]") else { return };
        for (name, verb) in current_pr_verbs() {
            fx.clear_log();
            assert_eq!(verb(&fx.loc), Err(GhError::NoPr), "{name}");
            let calls = fx.calls();
            assert!(
                calls.iter().all(|call| call.starts_with("pr|list|")),
                "{name}: acted without a verified PR: {calls:?}"
            );
        }
    }

    #[test]
    fn public_checkout_scope_overrides_enterprise_default_for_pr_and_actions() {
        let Some(fx) = fixture(ROWS_42) else { return };
        let forge = GithubCli::new();
        assert_eq!(forge.rerun_failed(&fx.loc, PrRef::Current).unwrap(), 1);

        let calls = fx.calls();
        assert!(
            calls.iter().any(|call| call.contains(
                "pr|list|--head|feature|--state|all|--json|number,state,headRefName,headRepository,headRepositoryOwner|--limit|20|--repo|github.com/org/base|"
            )),
            "branch lookup lost the public GitHub host: {calls:?}"
        );
        assert!(
            calls.iter().any(|call| call
                .contains("pr|view|42|--repo|github.com/org/base|--json|headRefName,headRefOid|")),
            "PR view lost its verified public repository: {calls:?}"
        );
        assert!(
            calls.iter().any(|call| call.contains(
                "run|list|--branch|feature|--json|databaseId,conclusion,headSha|--limit|20|--repo|github.com/org/base|"
            )),
            "Actions lookup lost the public repository: {calls:?}"
        );
        assert!(
            calls
                .iter()
                .any(|call| call.contains("run|rerun|7|--failed|--repo|github.com/org/base|")),
            "Actions mutation lost the public repository: {calls:?}"
        );
    }

    #[test]
    fn current_merge_cleans_the_local_branch_only_after_confirmed_merge() {
        let Some(fx) = fixture(ROWS_42) else { return };
        let forge = GithubCli::new();

        forge
            .merge_pr(
                &fx.loc,
                PrRef::Current,
                MergeMethod::Squash,
                true,
                None,
                false,
            )
            .unwrap();
        assert_eq!(
            fx.loc.git_text(&["branch", "--show-current"]).unwrap(),
            "feature"
        );
        assert!(
            fx.loc
                .git_out(&["show-ref", "--verify", "refs/heads/feature"])
                .is_some()
        );

        fx.set_pr_state("MERGED");
        forge
            .merge_pr(
                &fx.loc,
                PrRef::Current,
                MergeMethod::Squash,
                true,
                None,
                false,
            )
            .unwrap();
        assert_eq!(
            fx.loc.git_text(&["branch", "--show-current"]).unwrap(),
            "main"
        );
        assert!(
            fx.loc
                .git_out(&["show-ref", "--verify", "refs/heads/feature"])
                .is_none()
        );
    }

    #[test]
    fn current_merge_skips_local_cleanup_for_a_linked_worktree() {
        let Some(mut fx) = fixture(ROWS_42) else {
            return;
        };
        let root = match &fx.loc {
            GitLoc::Local(path) => path.clone(),
            GitLoc::Remote { .. } | GitLoc::Provider { .. } => return,
        };
        git(&root, &["checkout", "-q", "main"]);
        let linked = fx._repo.path().join("linked-feature");
        git(
            &root,
            &[
                "worktree",
                "add",
                "--quiet",
                linked.to_str().unwrap(),
                "feature",
            ],
        );
        fx.loc = GitLoc::Local(linked);
        fx.set_pr_state("MERGED");

        GithubCli::new()
            .merge_pr(
                &fx.loc,
                PrRef::Current,
                MergeMethod::Squash,
                true,
                None,
                false,
            )
            .unwrap();

        assert_eq!(
            fx.loc.git_text(&["branch", "--show-current"]).unwrap(),
            "feature"
        );
        assert!(
            fx.loc
                .git_out(&["show-ref", "--verify", "refs/heads/feature"])
                .is_some()
        );
    }

    #[test]
    fn issue_labels_with_commas_stay_one_label_each() {
        let Some(fx) = fixture("[]") else { return };
        let opts = CreateIssueOpts {
            title: "t".into(),
            body: None,
            labels: vec!["area: ui, ux".into(), "bug".into(), "say \"hi\"".into()],
        };
        let issue = GithubCli::new().issue_create(&fx.loc, &opts).unwrap();
        assert_eq!(issue.number, 9);
        let create = fx
            .calls()
            .into_iter()
            .find(|call| call.starts_with("issue|create|"))
            .unwrap();
        assert_eq!(
            create,
            "issue|create|--title|t|--label|\"area: ui, ux\"|--label|bug|--label|\"say \"\"hi\"\"\"|"
        );
    }

    #[test]
    fn numbered_review_rejects_a_blank_body_before_calling_gh() {
        let Some(fx) = fixture(ROWS_42) else { return };
        let forge = GithubCli::new();
        for state in [ReviewState::RequestChanges, ReviewState::Comment] {
            for body in [Some(""), Some("   "), None] {
                let result = forge.submit_review(&fx.loc, PrRef::Number(7), state, body, None);
                assert!(
                    matches!(&result, Err(GhError::Other(m)) if m.contains("body is required")),
                    "{state:?} {body:?}: {result:?}"
                );
            }
        }
        assert!(fx.calls().is_empty(), "gh ran: {:?}", fx.calls());
        forge
            .submit_review(
                &fx.loc,
                PrRef::Number(7),
                ReviewState::Comment,
                Some("  note  "),
                None,
            )
            .unwrap();
        assert_eq!(fx.calls(), vec!["pr|review|7|--comment|--body|note|"]);
    }

    #[test]
    fn github_conversation_provider_path_revises_prompt_for_comment_65() {
        let Some(fx) = fixture(ROWS_42) else { return };
        let make_response = |last_body: &str| {
            let comments = (2..=65)
                .map(|index| {
                    serde_json::json!({
                        "id": format!("COMMENT_{index}"),
                        "author": {"login": "reviewer"},
                        "body": if index == 65 { last_body } else { "older feedback" },
                        "createdAt": "2026-12-13T12:00:00Z",
                        "diffHunk": "@@ -1 +1 @@"
                    })
                })
                .collect::<Vec<_>>();
            serde_json::json!({"data":{"repository":{"pullRequest":{
                "reviewThreads":{"pageInfo":{"hasNextPage":false},"nodes":[{
                    "id":"THREAD_1","isResolved":false,"path":"src/lib.rs","line":42,
                    "comments":{"nodes":comments}
                }]}
            }}}})
        };
        let forge = GithubCli::new();
        fx.set_conversation(&make_response("old comment 65").to_string());
        let before_conversation = forge
            .conversation(
                &fx.loc,
                &RepoRef {
                    owner: "org".into(),
                    repo: "base".into(),
                },
                42,
            )
            .unwrap();
        let mut before = crate::review::PrReviewSnapshot {
            pr_number: 42,
            head_oid: "HEAD_1".into(),
            conversation: before_conversation,
            ..Default::default()
        };
        before.fetched_at = 1;
        let context = crate::pr_review_tasks::PrReviewTaskContext {
            forge: "github",
            repository: "org/base",
            pr_url: "https://github.com/org/base/pull/42",
            pr_title: "Review feedback",
            base: "main",
            worktree_path: "/wt/feature",
            role: "coder",
            prompt_template: crate::agent_task::default_prompt(
                crate::agent_task::TaskKind::PrReview,
            ),
        };
        let first = crate::pr_review_tasks::reconcile_review_tasks(&before, context, &[]).unwrap();
        let prior = crate::pr_review_tasks::ExistingReviewTask {
            id: 7,
            issue_id: first.upserts[0].issue_id.clone(),
            source_key: first.upserts[0].source_key.clone(),
            source_revision: first.upserts[0].source_revision.clone(),
            content_revision: first.upserts[0].content_revision.clone(),
            pending_source_revision: None,
            pending_content_revision: None,
            status: crate::issue::AgentDispatchStatus::Queued,
        };

        fx.set_conversation(&make_response("edited comment 65").to_string());
        let after_conversation = forge
            .conversation(
                &fx.loc,
                &RepoRef {
                    owner: "org".into(),
                    repo: "base".into(),
                },
                42,
            )
            .unwrap();
        let after = crate::review::PrReviewSnapshot {
            conversation: after_conversation,
            ..before
        };
        let revised =
            crate::pr_review_tasks::reconcile_review_tasks(&after, context, &[prior]).unwrap();
        assert_eq!(revised.upserts[0].existing_id, Some(7));
        assert_ne!(
            revised.upserts[0].source_revision,
            first.upserts[0].source_revision
        );
        assert!(revised.upserts[0].prompt.contains("edited comment 65"));
        let calls = fx.calls();
        assert_eq!(
            calls
                .iter()
                .filter(|call| call.starts_with("api|graphql|"))
                .count(),
            2
        );
        assert!(calls.iter().any(|call| call.contains("comments(last:64)")));
    }
}
