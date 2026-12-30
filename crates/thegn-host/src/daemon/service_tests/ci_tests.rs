use super::*;

#[test]
fn ci_logs_operation_deadline_is_ninety_seconds() {
    assert_eq!(
        CI_LOGS_OPERATION_DEADLINE,
        std::time::Duration::from_secs(90)
    );
}

#[tokio::test]
async fn ci_logs_rejects_malformed_ids_before_cache_or_provider_access() {
    let (service, _) = service(0);
    for (run_id, job_id) in [
        ("--help", "1"),
        ("01", "1"),
        ("1", "1e5"),
        ("1%2f2", "2"),
        ("1", "1#fragment"),
    ] {
        let result = service
            .ci_logs("/does/not/need/to/exist", run_id, job_id, None)
            .await;
        assert!(matches!(result, Err(ControlError::InvalidArgument(_))));
    }
}

#[tokio::test]
async fn ci_logs_rejects_zero_tail_lines_before_cache_or_provider_access() {
    let (service, _) = service(0);

    let result = service
        .ci_logs("/does/not/need/to/exist", "1", "2", Some(0))
        .await;

    assert!(matches!(result, Err(ControlError::InvalidArgument(_))));
}

#[tokio::test]
async fn ci_logs_reply_reports_whether_the_redactor_changed_the_cached_text() {
    let worktree = github_origin_worktree();
    let gh_bin = tempfile::tempdir().unwrap();
    let _gh = thegn_core::testenv::EnvGuard::fake_gh_account(gh_bin.path(), "41");
    write_ci_log_detail_fixture(gh_bin.path());
    let (service, _) = service(0);
    let repo_path = worktree.path().display().to_string();
    let worktree_path = repo_path.clone();
    service
        .with_db(move |db| {
            use thegn_core::store::WorkspaceStore;
            db.put_workspace(&repo_path, "repo", "repo")?;
            db.put_worktree(
                "repo/feature",
                &repo_path,
                &worktree_path,
                "feature",
                None,
                None,
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let cache_key = thegn_core::remote::GitLoc::worktree_cache_key(worktree.path());
    let mut changed = thegn_core::ci_log::CiLogEntry::new(
        cache_key.clone(),
        "1",
        "2",
        "job",
        "token=SYNTHETIC_TOKEN\nordinary\n",
        8,
        4096,
        10,
    );
    changed.head_sha = "known-head".into();
    changed.context = TEST_CI_CONTEXT.into();
    let mut unchanged = thegn_core::ci_log::CiLogEntry::new(
        cache_key.clone(),
        "1",
        "3",
        "job",
        "ordinary\n",
        8,
        4096,
        10,
    );
    unchanged.head_sha = "known-head".into();
    unchanged.context = TEST_CI_CONTEXT.into();
    service
        .with_db(move |db| {
            use thegn_core::store::CacheStore;
            db.put_ci_log(&changed)?;
            db.put_ci_log(&unchanged)
        })
        .await
        .unwrap();

    let reply = service
        .ci_logs(worktree.path().to_str().unwrap(), "1", "2", None)
        .await
        .unwrap();
    assert_eq!(reply.source, "cache");
    assert_eq!(reply.redaction_changed, Some(true));
    assert_eq!(reply.logs[0]["redaction_changed"], serde_json::json!(true));

    let reply = service
        .ci_logs(worktree.path().to_str().unwrap(), "1", "3", None)
        .await
        .unwrap();
    assert_eq!(reply.source, "cache");
    assert_eq!(reply.redaction_changed, Some(false));
    assert_eq!(reply.logs[0]["redaction_changed"], serde_json::json!(false));

    let mut legacy =
        thegn_core::ci_log::CiLogEntry::new(cache_key, "1", "3", "job", "ordinary\n", 8, 4096, 10);
    legacy.head_sha = "known-head".into();
    legacy.context = TEST_CI_CONTEXT.into();
    legacy.redaction_changed = None;
    service
        .with_db(move |db| {
            use thegn_core::store::CacheStore;
            db.put_ci_log(&legacy)
        })
        .await
        .unwrap();

    let reply = service
        .ci_logs(worktree.path().to_str().unwrap(), "1", "3", None)
        .await
        .unwrap();
    assert_eq!(reply.source, "cache");
    assert_eq!(reply.redaction_changed, None);
    assert!(reply.logs[0]["redaction_changed"].is_null());
}

#[tokio::test]
async fn ci_logs_cache_hit_does_not_widen_past_configured_line_policy() {
    let worktree = github_origin_worktree();
    let gh_bin = tempfile::tempdir().unwrap();
    let _gh = thegn_core::testenv::EnvGuard::fake_gh_account(gh_bin.path(), "41");
    write_ci_log_detail_fixture(gh_bin.path());
    let config = thegn_core::config::Config {
        ci: thegn_core::config_ci::CiConfig {
            log_tail_lines: 3,
            ..Default::default()
        },
        ..Default::default()
    };
    let (service, _) = service_with_config(0, config);
    let repo_path = worktree.path().display().to_string();
    let worktree_path = repo_path.clone();
    service
        .with_db(move |db| {
            use thegn_core::store::WorkspaceStore;
            db.put_workspace(&repo_path, "repo", "repo")?;
            db.put_worktree(
                "repo/feature",
                &repo_path,
                &worktree_path,
                "feature",
                None,
                None,
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let cache_key = thegn_core::remote::GitLoc::worktree_cache_key(worktree.path());
    let text = (0..8)
        .map(|line| format!("line {line}\n"))
        .collect::<String>();
    let mut entry =
        thegn_core::ci_log::CiLogEntry::new(cache_key, "1", "2", "job", &text, 8, 4096, 10);
    entry.head_sha = "known-head".into();
    entry.context = TEST_CI_CONTEXT.into();
    service
        .with_db(move |db| {
            use thegn_core::store::CacheStore;
            db.put_ci_log(&entry)
        })
        .await
        .unwrap();

    let reply = service
        .ci_logs(worktree.path().to_str().unwrap(), "1", "2", Some(20))
        .await
        .unwrap();
    assert_eq!(reply.source, "cache");
    assert_eq!(reply.logs.len(), 1);
    let served = reply.logs[0]["text"].as_str().unwrap();

    assert!(
        served.lines().count() <= 3,
        "a cache hit must honor log_tail_lines even when tail_lines requests more"
    );
}

#[tokio::test]
async fn ci_logs_miss_writes_and_reads_each_observed_attempt() {
    let worktree = github_origin_worktree();
    let gh_bin = tempfile::tempdir().unwrap();
    let _gh = thegn_core::testenv::EnvGuard::fake_gh_account(gh_bin.path(), "41");
    let attempt_file = gh_bin.path().join("attempt");
    std::fs::write(&attempt_file, "1").unwrap();
    write_attempt_ci_log_fixture(gh_bin.path(), &attempt_file);
    let (service, _) = service(0);
    let repo_path = worktree.path().display().to_string();
    let worktree_path = repo_path.clone();
    service
        .with_db(move |db| {
            use thegn_core::store::WorkspaceStore;
            db.put_workspace(&repo_path, "repo", "repo")?;
            db.put_worktree(
                "repo/feature",
                &repo_path,
                &worktree_path,
                "feature",
                None,
                None,
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let key = thegn_core::remote::GitLoc::worktree_cache_key(worktree.path());
    for (attempt, expected) in [(1_u64, "attempt-1-log\n"), (2, "attempt-2-log\n")] {
        std::fs::write(&attempt_file, attempt.to_string()).unwrap();
        let reply = service
            .ci_logs(worktree.path().to_str().unwrap(), "1", "2", None)
            .await
            .unwrap();
        assert_eq!(reply.source, "provider");
        let cached = service
            .with_db({
                let key = key.clone();
                move |db| {
                    use thegn_core::store::CacheStore;
                    db.get_ci_log_for_attempt(&key, "1", "2", Some(attempt))
                }
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cached.attempt, Some(attempt));
        assert_eq!(cached.text, expected);
    }

    let entries = service
        .with_db(move |db| {
            use thegn_core::store::CacheStore;
            db.list_ci_logs(&key)
        })
        .await
        .unwrap();
    assert_eq!(entries.len(), 2);
}

#[tokio::test]
async fn ci_logs_detail_failure_does_not_read_unknown_attempt_row() {
    let worktree = github_origin_worktree();
    let gh_bin = tempfile::tempdir().unwrap();
    let _gh = thegn_core::testenv::EnvGuard::fake_gh_account(gh_bin.path(), "41");
    let marker = gh_bin.path().join("logs-called");
    let gh = gh_bin.path().join("gh");
    std::fs::write(
            &gh,
            format!(
                "#!/bin/sh\ncase \" $* \" in\n  *\" api user \"*) printf '41\\n' ;;\n  *\"run view --json\"*) printf '[]\\n' ;;\n  *\"run view --job\"*) touch '{}'; printf 'fresh provider log\\n' ;;\n  *) printf '[]\\n' ;;\nesac\n",
                marker.display()
            ),
        )
        .unwrap();
    let (service, _) = service(0);
    let repo_path = worktree.path().display().to_string();
    let worktree_path = repo_path.clone();
    service
        .with_db(move |db| {
            use thegn_core::store::WorkspaceStore;
            db.put_workspace(&repo_path, "repo", "repo")?;
            db.put_worktree(
                "repo/feature",
                &repo_path,
                &worktree_path,
                "feature",
                None,
                None,
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let mut unknown = thegn_core::ci_log::CiLogEntry::new(
        thegn_core::remote::GitLoc::worktree_cache_key(worktree.path()),
        "1",
        "2",
        "job",
        "old unknown log\n",
        8,
        4096,
        1,
    );
    unknown.head_sha = "known-head".into();
    unknown.context = TEST_CI_CONTEXT.into();
    service
        .with_db(move |db| {
            use thegn_core::store::CacheStore;
            db.put_ci_log(&unknown)
        })
        .await
        .unwrap();

    let reply = service
        .ci_logs(worktree.path().to_str().unwrap(), "1", "2", None)
        .await
        .unwrap();
    assert_eq!(reply.source, "provider");
    assert!(
        marker.exists(),
        "a failed identity lookup must miss the cache"
    );
}

#[tokio::test]
async fn ci_log_fetch_permits_cap_concurrency() {
    static TEST_SEM: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let wait = std::time::Duration::from_millis(50);
    let a = acquire_fetch_permit(&TEST_SEM, wait).await.expect("first");
    let _b = acquire_fetch_permit(&TEST_SEM, wait).await.expect("second");
    assert_eq!(
        acquire_fetch_permit(&TEST_SEM, wait).await.err(),
        Some(CiLogFetchBusy)
    );
    drop(a);
    assert!(acquire_fetch_permit(&TEST_SEM, wait).await.is_ok());
}

#[test]
fn cancel_on_drop_sets_the_flag() {
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let guard = CancelOnDrop(flag.clone());
    assert!(!flag.load(std::sync::atomic::Ordering::Acquire));
    drop(guard);
    assert!(flag.load(std::sync::atomic::Ordering::Acquire));
}

#[tokio::test]
async fn ci_runs_dropped_request_cancels_the_provider() {
    // Mirrors the ci_runs wiring: guard held by the async fn, flag shared with the blocking closure.
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = cancel.clone();
    let request = async move {
        let _cancel_on_drop = CancelOnDrop(cancel);
        std::future::pending::<()>().await;
    };
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), request)
            .await
            .is_err()
    );
    assert!(seen.load(std::sync::atomic::Ordering::Acquire));
}

#[tokio::test]
async fn ci_runs_provider_fetch_concurrency_is_capped() {
    static TEST_SEM: tokio::sync::Semaphore =
        tokio::sync::Semaphore::const_new(MAX_CONCURRENT_CI_RUNS_FETCHES);
    let wait = std::time::Duration::from_millis(50);
    let _a = acquire_fetch_permit(&TEST_SEM, wait).await.expect("first");
    let _b = acquire_fetch_permit(&TEST_SEM, wait).await.expect("second");
    let busy = acquire_fetch_permit(&TEST_SEM, wait)
        .await
        .map_err(|CiLogFetchBusy| runs_busy_error());
    match busy {
        Err(ControlError::Unavailable(message)) => assert!(
            message.contains("2 CI run listings are already running"),
            "{message}"
        ),
        other => panic!("expected Unavailable, got {:?}", other.map(|_| ())),
    }
}

#[tokio::test]
async fn ci_log_fetch_permit_waits_then_proceeds() {
    static TEST_SEM: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let a = acquire_fetch_permit(&TEST_SEM, std::time::Duration::from_secs(2))
        .await
        .expect("first");
    let _b = acquire_fetch_permit(&TEST_SEM, std::time::Duration::from_secs(2))
        .await
        .expect("second");
    let waiter = acquire_fetch_permit(&TEST_SEM, std::time::Duration::from_secs(2));
    let release = async {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        drop(a);
    };
    let (got, ()) = tokio::join!(waiter, release);
    assert!(got.is_ok());
}

#[tokio::test]
async fn ci_log_flights_second_entry_waits_for_the_first_to_finish() {
    let flights = CiLogFlights::new();
    let key = ("wt".to_string(), "1".to_string(), "2".to_string());
    let first = flights
        .enter(key.clone(), std::time::Duration::from_secs(60))
        .await
        .expect("first");
    let waiter = flights.enter(key.clone(), std::time::Duration::from_secs(60));
    tokio::pin!(waiter);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(300), &mut waiter)
            .await
            .is_err(),
        "the second entry stays parked while the first owns the key"
    );
    drop(first);
    assert!(waiter.await.is_ok());
}

#[tokio::test]
async fn ci_log_flights_busy_after_the_wait_is_typed() {
    let flights = CiLogFlights::new();
    let key = ("wt".to_string(), "1".to_string(), "2".to_string());
    let first = flights
        .enter(key.clone(), std::time::Duration::from_secs(60))
        .await
        .expect("first");
    let busy = flights
        .enter(key.clone(), std::time::Duration::from_millis(30))
        .await;
    assert_eq!(busy.err(), Some(CiLogFlightBusy));
    drop(first);
    assert!(
        flights
            .enter(key, std::time::Duration::from_secs(60))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn ci_log_flights_distinct_jobs_do_not_wait_for_each_other() {
    let flights = CiLogFlights::new();
    let first = flights
        .enter(
            ("wt".to_string(), "1".to_string(), "2".to_string()),
            std::time::Duration::from_secs(60),
        )
        .await
        .expect("first");
    assert!(
        flights
            .enter(
                ("wt".to_string(), "1".to_string(), "3".to_string()),
                std::time::Duration::from_secs(60),
            )
            .await
            .is_ok()
    );
    assert!(
        flights
            .enter(
                ("other".to_string(), "1".to_string(), "2".to_string()),
                std::time::Duration::from_secs(60),
            )
            .await
            .is_ok()
    );
    drop(first);
}

#[tokio::test]
async fn ci_log_flights_forget_released_slots() {
    let flights = CiLogFlights::new();
    let first = flights
        .enter(
            ("wt".to_string(), "1".to_string(), "2".to_string()),
            std::time::Duration::from_secs(60),
        )
        .await
        .expect("first");
    drop(first);
    let second = flights
        .enter(
            ("wt".to_string(), "1".to_string(), "3".to_string()),
            std::time::Duration::from_secs(60),
        )
        .await
        .expect("second");
    assert_eq!(flights.slot_count(), 1);
    drop(second);
}

#[tokio::test]
async fn ci_logs_waits_for_an_inflight_fetch_then_serves_the_cache() {
    let worktree = github_origin_worktree();
    let gh_bin = tempfile::tempdir().unwrap();
    let _gh = thegn_core::testenv::EnvGuard::fake_gh_account(gh_bin.path(), "41");
    write_ci_log_detail_fixture(gh_bin.path());
    let config = thegn_core::config::Config {
        ci: thegn_core::config_ci::CiConfig {
            log_tail_lines: 3,
            ..Default::default()
        },
        ..Default::default()
    };
    let (service, _) = service_with_config(0, config);
    let repo_path = worktree.path().display().to_string();
    let worktree_path = repo_path.clone();
    service
        .with_db(move |db| {
            use thegn_core::store::WorkspaceStore;
            db.put_workspace(&repo_path, "repo", "repo")?;
            db.put_worktree(
                "repo/feature",
                &repo_path,
                &worktree_path,
                "feature",
                None,
                None,
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let cache_key = thegn_core::remote::GitLoc::worktree_cache_key(worktree.path());
    let held = CI_LOG_FLIGHTS
        .enter(
            (cache_key.clone(), "1".into(), "2".into()),
            std::time::Duration::from_secs(60),
        )
        .await
        .expect("flight");
    let text = (0..8)
        .map(|line| format!("line {line}\n"))
        .collect::<String>();
    let mut entry =
        thegn_core::ci_log::CiLogEntry::new(cache_key, "1", "2", "job", &text, 8, 4096, 10);
    entry.head_sha = "known-head".into();
    entry.context = TEST_CI_CONTEXT.into();
    let call = service.ci_logs(worktree.path().to_str().unwrap(), "1", "2", Some(20));
    tokio::pin!(call);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(300), &mut call)
            .await
            .is_err(),
        "ci.logs must remain pending while another request owns this job's flight"
    );
    service
        .with_db(move |db| {
            use thegn_core::store::CacheStore;
            db.put_ci_log(&entry)
        })
        .await
        .unwrap();
    drop(held);
    let reply = call.await.unwrap();
    assert_eq!(reply.source, "cache");
    assert_eq!(reply.logs.len(), 1);
    let served = reply.logs[0]["text"].as_str().unwrap();
    assert!(
        served.lines().count() <= 3,
        "a cache hit after waiting must honor log_tail_lines"
    );
}

/// Provider context of the fixture origin below. Cached CI rows are served
/// only when the worktree's current provider context is known and equal.
const TEST_CI_CONTEXT: &str = "github:github.com/o/b#account:41";

/// A GitHub-origin worktree with one commit on `feature`, so
/// `rev-parse --abbrev-ref HEAD` resolves; `detach` leaves HEAD detached.
#[expect(clippy::disallowed_methods)] // deterministic real-Git fixture, test only
fn github_origin_worktree_with_commit(detach: bool) -> tempfile::TempDir {
    let dir = github_origin_worktree();
    let commit = [
        "-c",
        "user.name=Thegn Test",
        "-c",
        "user.email=thegn@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "init",
    ];
    let detach_args = ["checkout", "-q", "--detach"];
    let steps: &[&[&str]] = if detach {
        &[&commit, &detach_args]
    } else {
        &[&commit]
    };
    for args in steps {
        let status = thegn_core::util::git_cmd(dir.path())
            .args(*args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }
    dir
}

/// Fake `gh` that appends each argv to `log` and, like the real CLI,
/// lists at most `--limit` of its `runs` runs.
fn fake_gh_run_list(bin_dir: &std::path::Path, log: &std::path::Path, runs: usize) -> bool {
    let row = |id: usize| {
        serde_json::json!({
            "databaseId": id,
            "name": "ci",
            "workflowName": "ci",
            "displayTitle": "ci",
            "headBranch": "feature",
            "headSha": "abc",
            "event": "push",
            "status": "completed",
            "conclusion": "success",
            "number": id,
            "createdAt": "2026-01-01T00:00:00Z",
            "updatedAt": "2026-01-01T00:01:00Z",
            "url": "https://github.com/o/b/actions/runs/1",
        })
    };
    for count in 1..=runs {
        let rows: Vec<serde_json::Value> = (1..=count).map(row).collect();
        std::fs::write(
            bin_dir.join(format!("runs-{count}.json")),
            serde_json::to_string(&rows).unwrap(),
        )
        .unwrap();
    }
    let script = format!(
        concat!(
            "#!/bin/sh\n",
            "printf '%s\\n' \"$*\" >> '{log}'\n",
            "case \" $* \" in\n",
            "  *\" api user \"*|*\" api \"*\"/user \"*) printf '41\\n' ;;\n",
            "  *\" run list \"*)\n",
            "    n={runs}\n",
            "    while [ \"$#\" -gt 0 ]; do\n",
            "      if [ \"$1\" = --limit ]; then n=$2; fi\n",
            "      shift\n",
            "    done\n",
            "    if [ \"$n\" -gt {runs} ]; then n={runs}; fi\n",
            "    cat '{dir}/runs-'\"$n\"'.json' ;;\n",
            "  *) printf '[]\\n' ;;\n",
            "esac\n",
        ),
        log = log.display(),
        runs = runs,
        dir = bin_dir.display(),
    );
    let gh = bin_dir.join("gh");
    std::fs::write(&gh, script).unwrap();
    thegn_core::fsperm::make_executable_for_test(&gh).is_ok()
}

#[expect(
    clippy::disallowed_methods,
    reason = "test runs an isolated child test process"
)]
fn run_fake_gh_test_in_subprocess(test_filter: &str) {
    let status = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .arg(test_filter)
        .arg("--nocapture")
        .env("THEGN_FAKE_GH_TEST_CHILD", "1")
        .status()
        .expect("spawn isolated fake-gh test process");
    assert!(status.success(), "fake-gh test subprocess failed");
}

async fn register_ci_worktree(service: &DaemonService, worktree: &std::path::Path) {
    let repo_path = worktree.display().to_string();
    let worktree_path = repo_path.clone();
    service
        .with_db(move |db| {
            use thegn_core::store::WorkspaceStore;
            db.put_workspace(&repo_path, "repo", "repo")?;
            db.put_worktree(
                "repo/feature",
                &repo_path,
                &worktree_path,
                "feature",
                None,
                None,
            )?;
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn ci_runs_on_a_detached_head_does_not_ask_the_provider_for_branch_head() {
    if std::env::var_os("THEGN_FAKE_GH_TEST_CHILD").is_none() {
        run_fake_gh_test_in_subprocess(
            "ci_runs_on_a_detached_head_does_not_ask_the_provider_for_branch_head",
        );
        return;
    }
    let worktree = github_origin_worktree_with_commit(true);
    let gh_bin = tempfile::tempdir().unwrap();
    let log = gh_bin.path().join("gh.log");
    if !fake_gh_run_list(gh_bin.path(), &log, 3) {
        return;
    }
    let path = format!(
        "{}:{}",
        gh_bin.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let _gh = thegn_core::testenv::EnvGuard::mutate_pairs(&[("PATH", Some(&path))]);
    let (service, _) = service(0);
    register_ci_worktree(&service, worktree.path()).await;

    let reply = service
        .ci_runs(worktree.path().to_str().unwrap(), 0)
        .await
        .unwrap();

    assert_eq!(reply.source, "provider");
    let calls = std::fs::read_to_string(&log).unwrap();
    let run_list = calls
        .lines()
        .find(|line| line.contains("run list"))
        .expect("provider run list call");
    assert!(
        !run_list.contains("--branch"),
        "detached HEAD must not filter by a branch: {run_list}"
    );
}

#[tokio::test]
async fn ci_runs_with_a_small_limit_keeps_the_full_shared_cache_row() {
    if std::env::var_os("THEGN_FAKE_GH_TEST_CHILD").is_none() {
        run_fake_gh_test_in_subprocess(
            "ci_runs_with_a_small_limit_keeps_the_full_shared_cache_row",
        );
        return;
    }
    let worktree = github_origin_worktree_with_commit(false);
    let gh_bin = tempfile::tempdir().unwrap();
    let log = gh_bin.path().join("gh.log");
    if !fake_gh_run_list(gh_bin.path(), &log, 5) {
        return;
    }
    let path = format!(
        "{}:{}",
        gh_bin.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let _gh = thegn_core::testenv::EnvGuard::mutate_pairs(&[("PATH", Some(&path))]);
    let config = thegn_core::config::Config {
        ci: thegn_core::config_ci::CiConfig {
            max_runs: 5,
            ..Default::default()
        },
        ..Default::default()
    };
    let (service, _) = service_with_config(0, config);
    register_ci_worktree(&service, worktree.path()).await;

    let reply = service
        .ci_runs(worktree.path().to_str().unwrap(), 1)
        .await
        .unwrap();
    assert_eq!(reply.source, "provider");
    assert_eq!(reply.runs.as_array().unwrap().len(), 1);

    let host_path = worktree.path().to_path_buf();
    let cached = service
        .with_db(move |db| {
            Ok(crate::ci_refresh::get_ci_cache_entry_for_branch(
                db, &host_path, "feature",
            ))
        })
        .await
        .unwrap()
        .expect("provider list written through");
    let cache = thegn_core::ci::decode_run_cache(&cached.0).unwrap();
    assert_eq!(
        cache.runs.len(),
        5,
        "ci.runs limit=1 must not shrink the shared cache row"
    );
}

fn write_ci_log_detail_fixture(bin_dir: &std::path::Path) {
    let gh = bin_dir.join("gh");
    std::fs::write(
            &gh,
            r#"#!/bin/sh
case " $* " in
  *" api user "*|*" api "*"/user "*) printf '41\n' ;;
  *"run view --json"*) printf '%s\n' '{"databaseId":1,"name":"build","status":"completed","conclusion":"failure","headSha":"known-head","jobs":[{"databaseId":2,"name":"job","status":"completed","conclusion":"failure","steps":[]},{"databaseId":3,"name":"job","status":"completed","conclusion":"failure","steps":[]}]}' ;;
  *"run view --job"*) printf 'provider log\n' ;;
  *) printf '[]\n' ;;
esac
"#,
        )
        .unwrap();
}

fn write_attempt_ci_log_fixture(bin_dir: &std::path::Path, attempt_file: &std::path::Path) {
    let gh = bin_dir.join("gh");
    let script = format!(
        r#"#!/bin/sh
case " $* " in
  *" api user "*|*" api "*"/user "*) printf '41\n' ;;
  *"run view --json"*) attempt=$(cat '{}'); printf '%s\n' "{{\"databaseId\":1,\"name\":\"build\",\"status\":\"completed\",\"conclusion\":\"failure\",\"headSha\":\"known-head\",\"attempt\":$attempt,\"jobs\":[{{\"databaseId\":2,\"name\":\"job\",\"status\":\"completed\",\"conclusion\":\"failure\",\"steps\":[]}}]}}" ;;
  *"run view --job"*) attempt=$(cat '{}'); printf 'attempt-%s-log\n' "$attempt" ;;
  *) printf '[]\n' ;;
esac
"#,
        attempt_file.display(),
        attempt_file.display(),
    );
    std::fs::write(gh, script).unwrap();
}

/// A real git worktree whose `origin` is a GitHub URL, so the daemon can
/// resolve a provider context for it.
#[expect(clippy::disallowed_methods)] // deterministic real-Git fixture, test only
fn github_origin_worktree() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        &["init", "-q", "-b", "feature"][..],
        &["remote", "add", "origin", "https://github.com/o/b.git"][..],
    ] {
        let status = thegn_core::util::git_cmd(dir.path())
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }
    dir
}
