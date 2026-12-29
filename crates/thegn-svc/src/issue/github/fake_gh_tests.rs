//! Scope/bounds tests that drive a fake `gh` shell script (Unix-only: needs
//! `sh` and executable-bit permissions). No real gh, no network.

use super::*;
use crate::issue::IssueError;
use thegn_core::issue::IssueStatus;

// ---- fake-`gh` driven scope/bounds tests (no real gh, no network) -----

fn make_exec(path: &std::path::Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Fake gh: logs argv (one line per call), tracks issue mutations, and answers
/// `create` with `create_url`; `view` echoes the repo it was asked for so a
/// wrong scope is visible in the result.
fn fake_gh(dir: &std::path::Path, create_url: &str) -> std::path::PathBuf {
    let script = dir.join("gh");
    let log = dir.join("argv.log");
    let body = r#"#!/bin/sh
echo "$*" >> @log@
state_file=@state@
title_file=@title@
fail_edit=@fail_edit@
lie_view=@lie_view@
case "$2" in
  create) echo @create_url@ ;;
  close) printf CLOSED > "$state_file" ;;
  reopen) printf OPEN > "$state_file" ;;
  edit)
    [ -f "$fail_edit" ] && exit 1
    title="$5"
    title="${title#"${title%%[![:space:]]*}"}"
    title="${title%"${title##*[![:space:]]}"}"
    printf '%s' "$title" > "$title_file" ;;
  view)
repo=""; num="$3"
while [ $# -gt 0 ]; do [ "$1" = "--repo" ] && repo="$2"; shift; done
[ -z "$repo" ] && repo="cwd/default"
state=OPEN; title=t
[ ! -f "$state_file" ] || state=$(cat "$state_file")
[ ! -f "$title_file" ] || title=$(cat "$title_file")
[ ! -f "$lie_view" ] || { state=OPEN; title=unexpected; }
echo '{"number":'"$num"',"title":"'"$title"'","state":"'"$state"'","url":"https://github.com/'"$repo"'/issues/'"$num"'"}' ;;
  *) echo '[]' ;;
esac
"#
    .replace("@log@", &log.display().to_string())
    .replace("@state@", &dir.join("state").display().to_string())
    .replace("@title@", &dir.join("title").display().to_string())
    .replace("@fail_edit@", &dir.join("fail-edit").display().to_string())
    .replace("@lie_view@", &dir.join("lie-view").display().to_string())
    .replace("@create_url@", create_url);
    make_exec(&script, &body);
    script
}

fn fake_gh_rows(dir: &std::path::Path, rows: usize) -> std::path::PathBuf {
    let json_path = dir.join("rows.json");
    let rows = (1..=rows)
        .map(|number| {
            serde_json::json!({
                "number": number,
                "title": "t",
                "state": "OPEN",
                "url": format!("https://github.com/o/r/issues/{number}")
            })
        })
        .collect::<Vec<_>>();
    std::fs::write(&json_path, serde_json::to_vec(&rows).unwrap()).unwrap();

    let script = dir.join("gh-rows");
    let log = dir.join("argv.log");
    let body = format!(
        "#!/bin/sh\necho \"$*\" >> '{}'\ncat '{}'\n",
        log.display(),
        json_path.display()
    );
    make_exec(&script, &body);
    script
}

fn backend(
    dir: &std::path::Path,
    gh: std::path::PathBuf,
    flags: &[&str],
    anchored: bool,
) -> GitHubIssuesBackend {
    let mut b = GitHubIssuesBackend::new(flags.iter().map(|s| s.to_string()).collect());
    b.program = Some(gh.into_os_string());
    if anchored {
        b.set_dir(Some(dir.to_path_buf()));
    }
    b
}

fn calls(dir: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("argv.log"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn draft(project: Option<&str>) -> IssueDraft {
    IssueDraft {
        title: "t".into(),
        project_id: project.map(str::to_owned),
        ..Default::default()
    }
}

#[tokio::test]
async fn create_draft_override_scopes_create_and_view() {
    let d = tempfile::tempdir().unwrap();
    let gh = fake_gh(d.path(), "https://github.com/drafted/repo/issues/5");
    let b = backend(d.path(), gh, &["--repo", "configured/repo"], true);
    let issue = b.create_issue(&draft(Some("drafted/repo"))).await.unwrap();
    assert_eq!(issue.id, "github:drafted/repo#5");
    let c = calls(d.path());
    assert!(c[0].contains("--repo drafted/repo"), "{c:?}");
    assert!(!c[0].contains("configured/repo"), "{c:?}");
    assert!(c[1].contains("--repo drafted/repo"), "{c:?}");
}

#[tokio::test]
async fn create_uses_configured_repo_and_rejects_foreign_result() {
    let d = tempfile::tempdir().unwrap();
    let gh = fake_gh(d.path(), "https://github.com/other/repo/issues/9");
    let b = backend(d.path(), gh, &["--repo", "configured/repo"], true);
    let err = b.create_issue(&draft(None)).await.unwrap_err();
    assert!(matches!(err, IssueError::Parse(_)), "{err:?}");
    assert!(calls(d.path())[0].contains("--repo configured/repo"));
    assert_eq!(calls(d.path()).len(), 1, "no follow-up view on mismatch");
}

#[tokio::test]
async fn mutations_without_any_scope_fail_closed() {
    let d = tempfile::tempdir().unwrap();
    let gh = fake_gh(d.path(), "https://github.com/o/r/issues/1");
    let b = backend(d.path(), gh, &[], false);
    assert!(matches!(
        b.create_issue(&draft(None)).await,
        Err(IssueError::Policy(_))
    ));
    let patch = IssuePatch {
        title: Some("x".into()),
        ..Default::default()
    };
    assert!(matches!(
        b.update_issue("github:7", &patch).await,
        Err(IssueError::Policy(_))
    ));
    assert!(calls(d.path()).is_empty(), "gh never invoked");
}

#[tokio::test]
async fn same_number_issues_stay_in_their_repo() {
    let d = tempfile::tempdir().unwrap();
    let gh = fake_gh(d.path(), "");
    let b = backend(d.path(), gh, &["--repo", "acct/default"], true);
    // scoped id wins over the account default
    let a = b.get_issue("github:a/one#3").await.unwrap();
    assert_eq!(a.issue.id, "github:a/one#3");
    // legacy bare id picks up the configured repo, not cwd
    let l = b.get_issue("github:3").await.unwrap();
    assert_eq!(l.issue.id, "github:acct/default#3");
    let p = IssuePatch {
        status: Some(IssueStatus::Done),
        ..Default::default()
    };
    let u = b.update_issue("3", &p).await.unwrap();
    assert_eq!(u.id, "github:acct/default#3");
    assert!(calls(d.path()).iter().all(|c| c.contains("--repo")));
}

#[tokio::test]
async fn compound_update_checks_github_postconditions() {
    let d = tempfile::tempdir().unwrap();
    let gh = fake_gh(d.path(), "");
    let b = backend(d.path(), gh, &["--repo", "acct/default"], true);
    let updated = b
        .update_issue(
            "github:acct/default#3",
            &IssuePatch {
                status: Some(IssueStatus::Done),
                title: Some("Renamed".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.status, IssueStatus::Done);
    assert_eq!(updated.title, "Renamed");
    assert_eq!(calls(d.path()).len(), 3);
}

#[tokio::test]
async fn title_postcondition_accepts_github_whitespace_normalization() {
    let d = tempfile::tempdir().unwrap();
    let gh = fake_gh(d.path(), "");
    let b = backend(d.path(), gh, &["--repo", "acct/default"], true);
    let updated = b
        .update_issue(
            "github:acct/default#3",
            &IssuePatch {
                title: Some(" Fix ".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.title, "Fix");
}

#[tokio::test]
async fn title_failure_after_status_reports_partial_update() {
    let d = tempfile::tempdir().unwrap();
    let gh = fake_gh(d.path(), "");
    std::fs::write(d.path().join("fail-edit"), "").unwrap();
    let b = backend(d.path(), gh, &["--repo", "acct/default"], true);
    let error = b
        .update_issue(
            "github:acct/default#3",
            &IssuePatch {
                status: Some(IssueStatus::Done),
                title: Some("Renamed".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        IssueError::PartialUpdate {
            applied,
            unapplied,
            unverified,
            ..
        } if applied == ["status"]
            && unapplied == ["title"]
            && unverified.is_empty()
    ));
    assert_eq!(calls(d.path()).len(), 2);
}

#[tokio::test]
async fn mismatched_github_refetch_reports_unverified_fields() {
    let d = tempfile::tempdir().unwrap();
    let gh = fake_gh(d.path(), "");
    std::fs::write(d.path().join("lie-view"), "").unwrap();
    let b = backend(d.path(), gh, &["--repo", "acct/default"], true);
    let error = b
        .update_issue(
            "github:acct/default#3",
            &IssuePatch {
                status: Some(IssueStatus::Done),
                title: Some("Renamed".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        IssueError::PartialUpdate {
            applied,
            unapplied,
            unverified,
            ..
        } if applied.is_empty()
            && unapplied.is_empty()
            && unverified == ["status", "title"]
    ));
}

#[tokio::test]
async fn conflicting_or_malformed_repo_flags_are_rejected() {
    let d = tempfile::tempdir().unwrap();
    let gh = fake_gh(d.path(), "");
    let b = backend(d.path(), gh.clone(), &["--repo", "a/b", "-R", "c/d"], true);
    assert!(matches!(
        b.create_issue(&draft(None)).await,
        Err(IssueError::Parse(_))
    ));
    let b = backend(d.path(), gh, &[], true);
    assert!(matches!(
        b.create_issue(&draft(Some("../evil"))).await,
        Err(IssueError::Parse(_))
    ));
    assert!(calls(d.path()).is_empty());
}

#[tokio::test]
async fn gh_errors_are_classified_and_redacted() {
    let d = tempfile::tempdir().unwrap();
    let script = d.path().join("gh");
    make_exec(
        &script,
        "#!/bin/sh\necho 'HTTP 500 token ghp_SECRET123 failed' >&2\nexit 1\n",
    );
    let b = backend(d.path(), script, &["--repo", "o/r"], true);
    let e = b.get_issue("github:o/r#1").await.unwrap_err();
    assert!(matches!(e, IssueError::Api(_)), "{e:?}");
    assert!(!e.to_string().contains("ghp_SECRET"), "{e}");

    let script = d.path().join("gh2");
    make_exec(&script, "#!/bin/sh\necho 'run gh auth login' >&2\nexit 4\n");
    let b = backend(d.path(), script, &["--repo", "o/r"], true);
    assert!(matches!(
        b.get_issue("github:o/r#1").await,
        Err(IssueError::Auth(_))
    ));
}

#[tokio::test]
async fn hung_gh_times_out_and_missing_gh_is_reported() {
    let d = tempfile::tempdir().unwrap();
    let script = d.path().join("gh");
    make_exec(&script, "#!/bin/sh\nsleep 30\n");
    let mut b = backend(d.path(), script, &[], true);
    b.limits.timeout = std::time::Duration::from_millis(150);
    assert!(matches!(
        b.get_issue("github:o/r#1").await,
        Err(IssueError::Timeout(_))
    ));
    b.program = Some(d.path().join("nope").into_os_string());
    let e = b.get_issue("github:o/r#1").await.unwrap_err();
    assert!(e.to_string().contains("not installed"), "{e}");
}

#[tokio::test]
async fn bare_id_read_without_any_scope_fails_closed() {
    let d = tempfile::tempdir().unwrap();
    let gh = fake_gh(d.path(), "");
    let b = backend(d.path(), gh, &[], false);
    assert!(matches!(
        b.get_issue("github:7").await,
        Err(IssueError::Policy(_))
    ));
    assert!(calls(d.path()).is_empty(), "gh never invoked");
}

#[tokio::test]
async fn attached_short_repo_flag_scopes_and_disagreement_is_rejected() {
    let d = tempfile::tempdir().unwrap();
    let gh = fake_gh(d.path(), "");
    let b = backend(d.path(), gh.clone(), &["-Ro/r"], false);
    let got = b.get_issue("github:3").await.unwrap();
    assert_eq!(got.issue.id, "github:o/r#3");
    let b = backend(d.path(), gh.clone(), &["-Ro/r", "--repo=a/b"], true);
    assert!(matches!(
        b.list_issues(&IssueFilter::default()).await,
        Err(IssueError::Parse(_))
    ));
    // a filter repo that disagrees with the configured flag is rejected too
    let b = backend(d.path(), gh, &["-R", "o/r"], true);
    let f = IssueFilter {
        repo: Some("x/y".into()),
        ..Default::default()
    };
    assert!(matches!(b.list_issues(&f).await, Err(IssueError::Parse(_))));
}

#[tokio::test]
async fn zero_list_and_search_limits_use_the_gh_default_page_size() {
    let d = tempfile::tempdir().unwrap();
    let gh = fake_gh(d.path(), "");
    let b = backend(d.path(), gh, &["--repo", "o/r"], true);

    b.list_issues(&IssueFilter::default()).await.unwrap();
    b.search("q", 0).await.unwrap();

    let logged = calls(d.path());
    assert_eq!(logged.len(), 2);
    assert!(logged[0].contains("--limit 101"), "{}", logged[0]);
    assert!(logged[1].contains("--limit 101"), "{}", logged[1]);
    assert!(!logged.iter().any(|call| call.contains("--limit 0")));
}

#[tokio::test]
async fn cap_zero_limit_list_over_the_cap_is_partial() {
    let dir = tempfile::tempdir().unwrap();
    let gh = fake_gh_rows(dir.path(), 101);
    let b = backend(dir.path(), gh, &["--repo", "o/r"], true);

    match b.list_issues(&IssueFilter::default()).await {
        Err(IssueError::PartialList { issues, reason }) => {
            assert_eq!(issues.len(), 100);
            assert!(reason.contains("100-issue cap"), "{reason}");
        }
        other => panic!("expected capped partial list, got {other:?}"),
    }
}

#[tokio::test]
async fn cap_zero_limit_list_of_exactly_the_cap_is_complete() {
    let dir = tempfile::tempdir().unwrap();
    let gh = fake_gh_rows(dir.path(), 100);
    let b = backend(dir.path(), gh, &["--repo", "o/r"], true);

    let issues = b.list_issues(&IssueFilter::default()).await.unwrap();
    assert_eq!(issues.len(), 100);
}

#[tokio::test]
async fn cap_zero_limit_search_over_the_cap_is_partial() {
    let dir = tempfile::tempdir().unwrap();
    let gh = fake_gh_rows(dir.path(), 101);
    let b = backend(dir.path(), gh, &["--repo", "o/r"], true);

    match b.search("q", 0).await {
        Err(IssueError::PartialList { issues, reason }) => {
            assert_eq!(issues.len(), 100);
            assert!(reason.contains("100-issue cap"), "{reason}");
        }
        other => panic!("expected capped partial search, got {other:?}"),
    }
}

#[tokio::test]
async fn cap_positive_limit_met_exactly_is_complete() {
    let dir = tempfile::tempdir().unwrap();
    let gh = fake_gh_rows(dir.path(), 5);
    let b = backend(dir.path(), gh, &["--repo", "o/r"], true);

    let issues = b
        .list_issues(&IssueFilter {
            limit: 5,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(issues.len(), 5);
    assert!(calls(dir.path())[0].contains("--limit 5"));
}

/// A git worktree in `dir/wt` with the supplied remotes. Fixture setup failures
/// are test failures so a skipped Git command cannot make a regression pass.
fn git_worktree(dir: &std::path::Path, remote_url: &str) -> std::path::PathBuf {
    git_worktree_with_remotes(dir, &[("origin", remote_url)])
}

fn git_worktree_with_remotes(
    dir: &std::path::Path,
    remotes: &[(&str, &str)],
) -> std::path::PathBuf {
    let wt = dir.join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    let git = |args: &[&str]| {
        let output = thegn_core::util::git_cmd(&wt)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap_or_else(|e| panic!("git {args:?} fixture command failed to start: {e}"));
        assert!(
            output.status.success(),
            "git {args:?} fixture command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-q"]);
    for (name, url) in remotes {
        git(&["remote", "add", name, url]);
    }
    wt
}

/// Fake gh that answers every list with one row and every view with one
/// issue, all under `https://ghe.example/o/r` (as `gh` does when it resolves
/// the repository from a GitHub Enterprise remote).
fn fake_gh_enterprise(dir: &std::path::Path) -> std::path::PathBuf {
    let script = dir.join("gh-ghe");
    let log = dir.join("argv.log");
    let row = r#"{"number":7,"title":"t","state":"OPEN","url":"https://ghe.example/o/r/issues/7"}"#;
    let body = format!(
        "#!/bin/sh\necho \"$*\" >> '{}'\nif [ \"$1\" = auth ] && [ \"$2\" = status ]; then\n  case \"$4\" in\n    ghe.example|github.com) exit 0 ;;\n  esac\n  echo 'You are not logged into any GitHub hosts. To log in, run: gh auth login' >&2\n  exit 1\nfi\ncase \"$2\" in\n  view) echo '{row}' ;;\n  *) echo '[{row}]' ;;\nesac\n",
        log.display()
    );
    make_exec(&script, &body);
    script
}

/// Regression (THE-3438): a backend anchored to a GitHub Enterprise worktree,
/// with no host-qualified `--repo` and no `GH_HOST`, admits the enterprise
/// URLs `gh` returns (resolved from the worktree's remote) instead of
/// expecting github.com and failing the whole list/get.
#[tokio::test]
async fn enterprise_worktree_without_gh_host_admits_remote_host() {
    for remote in ["https://ghe.example/o/r.git", "git@ghe.example:o/r.git"] {
        let d = tempfile::tempdir().unwrap();
        let wt = git_worktree(d.path(), remote);
        let gh = fake_gh_enterprise(d.path());
        let mut b = GitHubIssuesBackend::new(Vec::new());
        b.program = Some(gh.into_os_string());
        b.gh_host_override = Some(None);
        b.set_dir(Some(wt));

        let issues = b
            .list_issues(&IssueFilter::default())
            .await
            .unwrap_or_else(|e| panic!("{remote}: list failed: {e:?}"));
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].id, "github:ghe.example/o/r#7", "{remote}");

        let searched = b.search("t", 10).await.unwrap();
        assert_eq!(searched[0].id, "github:ghe.example/o/r#7", "{remote}");

        let detail = b.get_issue("github:7").await.unwrap();
        assert_eq!(detail.issue.id, "github:ghe.example/o/r#7", "{remote}");
    }
}

/// Regression: gh skips an earlier GitLab remote, selects the authenticated
/// GitHub Enterprise origin, and observes a Git URL rewrite in `remote -v`.
#[tokio::test]
async fn worktree_host_selection_skips_unauthenticated_remote_and_uses_rewrite() {
    let d = tempfile::tempdir().unwrap();
    let wt = git_worktree_with_remotes(
        d.path(),
        &[
            ("upstream", "https://gitlab.example/group/project.git"),
            ("origin", "https://rewrite.example/o/r.git"),
        ],
    );
    let config = thegn_core::util::git_cmd(&wt)
        .args([
            "config",
            "url.https://ghe.example/.insteadOf",
            "https://rewrite.example/",
        ])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap_or_else(|e| panic!("git URL rewrite fixture command failed to start: {e}"));
    assert!(
        config.status.success(),
        "git URL rewrite fixture command failed: {}",
        String::from_utf8_lossy(&config.stderr)
    );

    let gh = fake_gh_enterprise(d.path());
    let mut b = GitHubIssuesBackend::new(Vec::new());
    b.program = Some(gh.into_os_string());
    b.gh_host_override = Some(None);
    b.set_dir(Some(wt));

    let issues = b.list_issues(&IssueFilter::default()).await.unwrap();
    assert_eq!(issues[0].id, "github:ghe.example/o/r#7");

    // The same skipped upstream case keeps an origin on github.com at the
    // default host while proving gh's host filter reaches that origin.
    let d = tempfile::tempdir().unwrap();
    let wt = git_worktree_with_remotes(
        d.path(),
        &[
            ("upstream", "https://gitlab.example/group/project.git"),
            ("origin", "https://github.com/o/r.git"),
        ],
    );
    let gh = fake_gh_enterprise(d.path());
    let mut b = GitHubIssuesBackend::new(Vec::new());
    b.program = Some(gh.into_os_string());
    b.gh_host_override = Some(None);
    b.set_dir(Some(wt));
    assert_eq!(b.expected_host(None).await.unwrap(), None);
    let auth_calls = std::fs::read_to_string(d.path().join("argv.log")).unwrap();
    assert!(auth_calls.contains("auth status --hostname gitlab.example"));
    // github.com is the default host, so it is taken without an auth probe.
    assert!(!auth_calls.contains("auth status --hostname github.com"));
}

/// Regression (HUNT2-perf-svc-25): remotes that share one host with a
/// confirmed lack of authentication cost one `gh auth status` probe per
/// lookup, not one per remote.
#[tokio::test]
async fn worktree_host_selection_probes_a_shared_remote_host_once() {
    let d = tempfile::tempdir().unwrap();
    let wt = git_worktree_with_remotes(
        d.path(),
        &[
            ("upstream", "https://gitlab.example/group/project.git"),
            ("github", "https://GitLab.example/me/project.git"),
            ("origin", "https://ghe.example/o/r.git"),
        ],
    );
    let gh = fake_gh_enterprise(d.path());
    let mut b = GitHubIssuesBackend::new(Vec::new());
    b.program = Some(gh.into_os_string());
    b.gh_host_override = Some(None);
    b.set_dir(Some(wt));

    // `upstream` and `github` both outrank `origin`, so the shared host is
    // reached twice before the authenticated origin is found.
    assert_eq!(
        b.expected_host(None).await.unwrap().as_deref(),
        Some("ghe.example")
    );
    let probes = calls(d.path())
        .into_iter()
        .filter(|call| {
            call.to_ascii_lowercase()
                .starts_with("auth status --hostname gitlab.example")
        })
        .count();
    assert_eq!(probes, 1, "one probe per distinct remote host");
}

/// Regression (HUNT2-perf-svc-25): a transient auth-probe failure must not
/// cache the host as unauthenticated, so a later remote sharing it is probed.
#[tokio::test]
async fn worktree_host_selection_retries_after_transient_auth_probe() {
    let d = tempfile::tempdir().unwrap();
    let wt = git_worktree_with_remotes(
        d.path(),
        &[
            ("upstream", "https://ghe.example/a/b.git"),
            ("github", "https://ghe.example/c/d.git"),
            ("origin", "https://github.com/o/r.git"),
        ],
    );
    let script = d.path().join("gh-transient");
    let log = d.path().join("argv.log");
    let marker = d.path().join("failed-once");
    let body = format!(
        "#!/bin/sh\necho \"$*\" >> '{}'\nif [ \"$1\" = auth ] && [ \"$2\" = status ]; then\n  if [ ! -f '{}' ]; then\n    : > '{}'\n    echo 'HTTP 503 Service Unavailable' >&2\n    exit 1\n  fi\n  exit 0\nfi\n",
        log.display(),
        marker.display(),
        marker.display(),
    );
    make_exec(&script, &body);
    let mut b = GitHubIssuesBackend::new(Vec::new());
    b.program = Some(script.into_os_string());
    b.gh_host_override = Some(None);
    b.set_dir(Some(wt));

    assert_eq!(
        b.expected_host(None).await.unwrap().as_deref(),
        Some("ghe.example")
    );
    let probes = calls(d.path())
        .into_iter()
        .filter(|call| {
            call.to_ascii_lowercase()
                .starts_with("auth status --hostname ghe.example")
        })
        .count();
    assert_eq!(
        probes, 2,
        "a transient failure is retried for the next remote"
    );
}

/// Regression (HUNT2-perf-svc-25): a transient `ssh -G` failure is retried for
/// the next remote sharing the alias instead of caching the unresolved alias.
#[tokio::test]
async fn worktree_host_selection_retries_ssh_after_failed_resolution() {
    let d = tempfile::tempdir().unwrap();
    let wt = git_worktree_with_remotes(
        d.path(),
        &[
            ("upstream", "git@ghe-alias:o/one.git"),
            ("github", "git@ghe-alias:o/two.git"),
            ("origin", "https://github.com/o/r.git"),
        ],
    );
    let ssh = d.path().join("ssh");
    let ssh_log = d.path().join("ssh.log");
    let marker = d.path().join("ssh-failed-once");
    let ssh_body = format!(
        "#!/bin/sh\necho \"$*\" >> '{}'\nif [ ! -f '{}' ]; then\n  : > '{}'\n  echo 'ssh: connect to host ghe-alias port 22: Connection timed out' >&2\n  exit 255\nfi\nprintf 'hostname ghe.example\\n'\n",
        ssh_log.display(),
        marker.display(),
        marker.display(),
    );
    make_exec(&ssh, &ssh_body);
    let gh = d.path().join("gh-ssh");
    let log = d.path().join("argv.log");
    let gh_body = format!(
        "#!/bin/sh\necho \"$*\" >> '{}'\nif [ \"$1\" = auth ] && [ \"$2\" = status ]; then\n  if [ \"$4\" = ghe.example ]; then\n    exit 0\n  fi\n  echo 'You are not logged into any GitHub hosts. To log in, run: gh auth login' >&2\n  exit 1\nfi\n",
        log.display(),
    );
    make_exec(&gh, &gh_body);

    let host = worktree_remote_host_with_ssh(&wt, Some(gh.as_os_str()), ssh.as_os_str()).await;
    assert_eq!(host.as_deref(), Some("ghe.example"));
    let probes = calls(d.path())
        .into_iter()
        .filter(|call| {
            call.to_ascii_lowercase()
                .starts_with("auth status --hostname ghe-alias")
        })
        .count();
    assert_eq!(probes, 1, "unresolved alias is probed before retrying ssh");
    let ssh_calls = std::fs::read_to_string(&ssh_log).unwrap_or_default();
    assert_eq!(ssh_calls.lines().count(), 2, "failed ssh -G is retried");
}

/// A github.com worktree keeps the default (unqualified ids), and a remote
/// host is never consulted when the configured `--repo` already decides.
#[tokio::test]
async fn github_com_worktree_and_configured_repo_keep_default_host() {
    let d = tempfile::tempdir().unwrap();
    let wt = git_worktree(d.path(), "https://github.com/o/r.git");
    let gh = fake_gh_rows(d.path(), 1);
    let mut b = GitHubIssuesBackend::new(Vec::new());
    b.program = Some(gh.clone().into_os_string());
    b.gh_host_override = Some(None);
    b.set_dir(Some(wt.clone()));
    let issues = b.list_issues(&IssueFilter::default()).await.unwrap();
    assert_eq!(issues[0].id, "github:o/r#1");

    // An enterprise remote does not override an explicit unqualified --repo
    // (which `gh` sends to github.com).
    let d2 = tempfile::tempdir().unwrap();
    let wt2 = git_worktree(d2.path(), "https://ghe.example/o/r.git");
    let mut b = GitHubIssuesBackend::new(vec!["--repo".into(), "o/r".into()]);
    b.program = Some(gh.into_os_string());
    b.gh_host_override = Some(None);
    b.set_dir(Some(wt2));
    let issues = b.list_issues(&IssueFilter::default()).await.unwrap();
    assert_eq!(issues[0].id, "github:o/r#1");
}
