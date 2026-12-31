use super::*;

#[test]
fn registered_issue_root_matching_rules() {
    use std::path::PathBuf;
    let workspaces = [ws("/r")];
    let local = wt_row("/r-wt", "/r", "local");
    let remote = wt_row("/prov/wt", "/r", r#"{"kind":"provider"}"#);
    let rows = [local, remote];
    let panics = |_: &str| -> PathBuf { panic!("canonicalizer must not run on an exact match") };
    // exact workspace + exact local worktree: registry root, no canonicalize
    assert_eq!(
        registered_issue_root(&workspaces, &rows, "/r", panics),
        Some(IssueRoot::Repo("/r".into()))
    );
    assert_eq!(
        registered_issue_root(&workspaces, &rows, "/r-wt", panics),
        Some(IssueRoot::Repo("/r".into()))
    );
    // exact remote match: registered, global, no canonicalize
    assert_eq!(
        registered_issue_root(&workspaces, &rows, "/prov/wt", panics),
        Some(IssueRoot::Global)
    );
    // alias of a local worktree matches and returns the registry root
    let alias = |p: &str| PathBuf::from(p.replace("/alias", "/r-wt"));
    assert_eq!(
        registered_issue_root(&workspaces, &rows, "/alias", alias),
        Some(IssueRoot::Repo("/r".into()))
    );
    // a path that canonicalizes equal to a REMOTE row is not alias-matched
    let to_remote = |p: &str| PathBuf::from(p.replace("/alias", "/prov/wt"));
    assert_eq!(
        registered_issue_root(&workspaces, &rows, "/alias", to_remote),
        None
    );
}

#[tokio::test]
async fn issue_repo_context_applies_overlay_for_registered_root_and_worktree() {
    use crate::repo_issues::test_support::{overlay_repo, two_account_config};
    let repo = overlay_repo();
    let wt = tempfile::tempdir().unwrap();
    let (svc, _rx) = service_with_config(0, two_account_config());
    let (r, w) = (
        repo.path().display().to_string(),
        wt.path().display().to_string(),
    );
    svc.with_db(move |db| {
        use thegn_core::store::WorkspaceStore;
        db.put_workspace(&r, "repo", "repo")?;
        db.put_worktree("repo/feature", &r, &w, "feature", None, None)?;
        Ok(())
    })
    .await
    .unwrap();

    for path in [repo.path(), wt.path()] {
        let scoped = svc
            .issue_config_for_repo(Some(&path.display().to_string()))
            .await
            .unwrap();
        assert_eq!(scoped.issue_accounts.len(), 1, "{path:?}");
        assert_eq!(scoped.linear.team_id, "TEAM-PIN");
        assert_eq!(scoped.kaneo.project_id, "PROJECT-PIN");
    }
    let global = svc.issue_config_for_repo(None).await.unwrap();
    assert_eq!(global.issue_accounts.len(), 2);
    assert_eq!(global.linear.team_id, svc.config.issues.linear.team_id);
}

#[tokio::test]
async fn issue_repo_context_uses_reloaded_issue_credentials() {
    let (mut svc, _rx) = service(0);
    svc.daemon_id = "the4588-live-issue-config".into();
    let mut reloaded = (*svc.config).clone();
    reloaded
        .issues
        .issue_accounts
        .push(thegn_core::config::IssueAccount {
            name: "linear-live".into(),
            provider: thegn_core::config::IssueProviderKind::Linear,
            enabled: true,
            token: "keyring:linear-blakeashleyjr".into(),
            ..Default::default()
        });

    crate::daemon::view_config::apply(&svc, Arc::new(reloaded));

    let issues = svc.issue_config_for_repo(None).await.unwrap();
    let token = issues
        .issue_accounts
        .iter()
        .find(|account| account.name == "linear-live")
        .map(|account| account.token.as_str());
    assert_eq!(token, Some("keyring:linear-blakeashleyjr"));

    let repo = tempfile::tempdir().unwrap();
    let repo_path = repo.path().display().to_string();
    let registered_path = repo_path.clone();
    svc.with_db(move |db| {
        use thegn_core::store::WorkspaceStore;
        db.put_workspace(&registered_path, "repo", "repo")?;
        Ok(())
    })
    .await
    .unwrap();

    let scoped = svc.issue_config_for_repo(Some(&repo_path)).await.unwrap();
    let scoped_token = scoped
        .issue_accounts
        .iter()
        .find(|account| account.name == "linear-live")
        .map(|account| account.token.as_str());
    assert_eq!(scoped_token, Some("keyring:linear-blakeashleyjr"));
}

#[tokio::test]
async fn issue_repo_context_miss_is_uniform() {
    use crate::repo_issues::test_support::overlay_repo;
    let registered = overlay_repo();
    let svc = service_with_registered(registered.path(), registered.path()).await;
    // A real, perfectly good git repo that is NOT registered.
    let unregistered = overlay_repo();
    // An existing non-repo directory and a path that does not exist.
    let non_repo = tempfile::tempdir().unwrap();
    let missing = non_repo.path().join("does-not-exist");
    let mut errors = Vec::new();
    for p in [unregistered.path(), non_repo.path(), missing.as_path()] {
        let shown = p.display().to_string();
        let e = svc.issue_config_for_repo(Some(&shown)).await.unwrap_err();
        assert_uniform_miss(&e, &shown);
        errors.push(e.to_string().replace(&shown, "<p>"));
    }
    assert!(
        errors.windows(2).all(|w| w[0] == w[1]),
        "miss errors must be identical modulo the echoed path: {errors:?}"
    );
}

#[tokio::test]
async fn issue_repo_context_rejects_empty_and_relative_before_anything_else() {
    let (svc, _rx) = service(0);
    for bad in ["", ".", "foo"] {
        let e = svc.issue_config_for_repo(Some(bad)).await.unwrap_err();
        assert!(
            matches!(e, ControlError::InvalidArgument(_)),
            "{bad:?}: {e:?}"
        );
    }
}

#[tokio::test]
async fn issue_repo_context_truncates_echoed_path() {
    let (svc, _rx) = service(0);
    let long = format!("/{}", "a".repeat(5000));
    let e = svc.issue_config_for_repo(Some(&long)).await.unwrap_err();
    assert!(e.to_string().len() < 400, "{}", e.to_string().len());
    let rel = "b".repeat(5000);
    let e = svc.issue_config_for_repo(Some(&rel)).await.unwrap_err();
    assert!(e.to_string().len() < 400);
}

/// Each of the four `issues_*` methods threads `Some(repo)` through the
/// confinement: an unregistered repo is refused before any tracker call.
#[tokio::test]
async fn every_issues_method_confines_an_explicit_repo() {
    let (svc, _rx) = service(0);
    let repo = Some("/not/registered");
    let filter = thegn_core::issue::IssueFilter::default();
    let patch = thegn_core::issue::IssuePatch::default();
    let results = [
        svc.issues_list(&filter, repo).await.map(|_| ()),
        svc.issues_get("linear:T-1", repo, None).await.map(|_| ()),
        svc.issues_update("linear:T-1", &patch, repo, None)
            .await
            .map(|_| ()),
        svc.issues_comment("linear:T-1", "hi", repo, None).await,
    ];
    for r in results {
        assert_uniform_miss(&r.unwrap_err(), "/not/registered");
    }
}

/// A Jira instance that answers every request with the next canned response,
/// repeating the last one.
async fn fake_jira(responses: Vec<(u16, String)>) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut served = 0;
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = Vec::new();
            let mut chunk = [0u8; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&chunk[..n]),
                }
            }
            let (status, body) = &responses[served.min(responses.len() - 1)];
            served += 1;
            let reply = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            if stream.write_all(reply.as_bytes()).await.is_err() {
                break;
            }
        }
    });
    url
}

/// A Jira search page. `total` above the rows served so far asks for another.
fn jira_page(keys: &[&str], total: usize) -> (u16, String) {
    let issues: Vec<_> = keys
        .iter()
        .map(|key| {
            serde_json::json!({
                "id": key,
                "key": key,
                "self": format!("http://jira.example/{key}"),
                "fields": { "summary": key },
            })
        })
        .collect();
    let body = serde_json::json!({ "startAt": 0, "total": total, "issues": issues });
    (200, body.to_string())
}

fn jira_refusal(status: u16) -> (u16, String) {
    (status, "{}".into())
}

/// A service with one Jira account per `(name, responses)`, in that order.
async fn jira_service(accounts: Vec<(&str, Vec<(u16, String)>)>) -> DaemonService {
    let mut config = thegn_core::config::Config::default();
    for (name, responses) in accounts {
        config
            .issues
            .issue_accounts
            .push(thegn_core::config::IssueAccount {
                name: name.into(),
                provider: thegn_core::config::IssueProviderKind::Jira,
                base_url: fake_jira(responses).await,
                token: "synthetic-token".into(),
                api_version: thegn_core::config::JiraApiVersion::V2,
                ..Default::default()
            });
    }
    service_with_config(0, config).0
}

#[tokio::test]
async fn issues_list_all_failed_accounts_are_named_with_a_reason_class() {
    let svc = jira_service(vec![
        ("work", vec![jira_refusal(401)]),
        ("home", vec![jira_refusal(403)]),
    ])
    .await;
    let filter = thegn_core::issue::IssueFilter::default();
    match svc.issues_list(&filter, None).await {
        Err(ControlError::FailedPrecondition(message)) => assert_eq!(
            message,
            "issues.list: every configured account errored (jira/work: auth; jira/home: auth)"
        ),
        other => panic!("expected FailedPrecondition, got {other:?}"),
    }
}

#[tokio::test]
async fn issues_list_all_failed_is_unavailable_when_a_retry_may_succeed() {
    let svc = jira_service(vec![
        ("work", vec![jira_refusal(401)]),
        ("home", vec![jira_refusal(503)]),
    ])
    .await;
    let filter = thegn_core::issue::IssueFilter::default();
    match svc.issues_list(&filter, None).await {
        Err(ControlError::Unavailable(message)) => assert!(
            message.contains("jira/work: auth; jira/home: other"),
            "{message}"
        ),
        other => panic!("expected Unavailable, got {other:?}"),
    }
}

#[tokio::test]
async fn issues_list_all_failed_names_accounts_from_earlier_pages() {
    let names = ["a", "b", "c", "d", "e"];
    let svc = jira_service(
        names
            .iter()
            .map(|name| (*name, vec![jira_refusal(401)]))
            .collect(),
    )
    .await;
    // One request reads at most four accounts, so the fifth is on a second page.
    let mut filter = thegn_core::issue::IssueFilter::default();
    let first = svc.issues_list(&filter, None).await.unwrap();
    filter.cursor = first.cursor;
    match svc.issues_list(&filter, None).await {
        Err(ControlError::FailedPrecondition(message)) => {
            for name in names {
                assert!(message.contains(&format!("jira/{name}: auth")), "{message}");
            }
        }
        other => panic!("expected FailedPrecondition, got {other:?}"),
    }
}

#[tokio::test]
async fn issues_list_one_failed_and_one_empty_account_is_a_listing_with_a_gap() {
    let svc = jira_service(vec![
        ("work", vec![jira_refusal(401)]),
        ("home", vec![jira_page(&[], 0)]),
    ])
    .await;
    let filter = thegn_core::issue::IssueFilter::default();
    let listing = svc.issues_list(&filter, None).await.unwrap();

    assert!(listing.issues.is_empty());
    assert!(!listing.complete);
    assert_eq!(listing.incomplete.len(), 1);
    assert_eq!(listing.incomplete[0].account, "work");
    assert_eq!(listing.incomplete[0].kind, "failed");
    assert!(listing.incomplete[0].reason.contains("401"));
}

#[tokio::test]
async fn issues_list_keeps_partial_rows_and_reports_the_gap() {
    // `work` promises five rows and then returns none: a partial listing.
    let svc = jira_service(vec![
        ("work", vec![jira_page(&["A-1"], 5), jira_page(&[], 5)]),
        ("home", vec![jira_page(&["B-1"], 1)]),
    ])
    .await;
    let filter = thegn_core::issue::IssueFilter::default();
    let listing = svc.issues_list(&filter, None).await.unwrap();

    let ids: Vec<_> = listing.issues.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(ids, ["jira:A-1", "jira:B-1"]);
    assert!(!listing.complete);
    assert_eq!(listing.incomplete.len(), 1);
    assert_eq!(listing.incomplete[0].account, "work");
    assert_eq!(listing.incomplete[0].kind, "partial");
}

#[tokio::test]
async fn issues_list_aggregate_limit_keeps_the_rest_behind_a_cursor() {
    let svc = jira_service(vec![("work", vec![jira_page(&["A-1", "A-2"], 2)])]).await;
    let filter = thegn_core::issue::IssueFilter {
        limit: 1,
        ..Default::default()
    };
    let listing = svc.issues_list(&filter, None).await.unwrap();

    assert_eq!(listing.issues.len(), 1);
    assert!(!listing.complete);
    assert!(listing.cursor.is_some());
}

#[tokio::test]
async fn issues_account_unknown_is_invalid_argument_without_a_backend_call() {
    let (svc, _rx) = service(0);
    let patch = thegn_core::issue::IssuePatch::default();
    for result in [
        svc.issues_get("linear:T-1", None, Some("work"))
            .await
            .map(|_| ()),
        svc.issues_update("linear:T-1", &patch, None, Some("work"))
            .await
            .map(|_| ()),
        svc.issues_comment("linear:T-1", "hi", None, Some("work"))
            .await,
    ] {
        match result {
            Err(ControlError::InvalidArgument(message)) => assert!(
                message.contains("no configured linear issue account named work"),
                "{message}"
            ),
            Err(error) => panic!("expected InvalidArgument, got {error:?}"),
            Ok(()) => panic!("unknown account unexpectedly routed"),
        }
    }
}

#[tokio::test]
async fn issues_account_requires_a_namespaced_id_and_a_valid_account() {
    let (svc, _rx) = service(0);
    let unnamespaced = svc.issues_get("T-1", None, Some("work")).await;
    assert!(
        matches!(unnamespaced, Err(ControlError::InvalidArgument(message)) if message.contains("`<provider>:<key>`"))
    );

    for account in ["", "has space"] {
        let result = svc.issues_get("linear:T-1", None, Some(account)).await;
        assert!(
            matches!(result, Err(ControlError::InvalidArgument(message)) if message.contains("invalid issue ref account"))
        );
    }
}

#[test]
fn control_issue_ref_preserves_plugin_provider_namespace() {
    let issue_ref = control_issue_ref("plugin:demo:issue-1", "plugin-demo").unwrap();
    assert_eq!(issue_ref.provider, "plugin:demo");
    assert_eq!(issue_ref.account, "plugin-demo");
    assert_eq!(issue_ref.id, "plugin:demo:issue-1");
}

#[test]
fn unavailable_plugin_issue_keeps_default_precondition_error() {
    assert!(matches!(
        unavailable_plugin_issue("plugin:missing:issue-1"),
        ControlError::FailedPrecondition(message)
            if message.contains("plugin issue provider is unavailable")
    ));
}

#[tokio::test]
async fn issues_account_keeps_repo_confinement_first() {
    let (svc, _rx) = service(0);
    let result = svc
        .issues_get("linear:T-1", Some("/not/registered"), Some("work"))
        .await;
    match result {
        Err(error) => assert_uniform_miss(&error, "/not/registered"),
        Ok(_) => panic!("unregistered repo unexpectedly routed"),
    }
}

#[test]
fn issue_router_errors_keep_typed_control_statuses() {
    use thegn_svc::issue::IssueError;

    match issue_router_control_error(
        "update",
        "linear:T-1",
        IssueError::Api("Linear update failed: permission denied".into()),
    ) {
        ControlError::FailedPrecondition(message) => {
            assert!(message.contains("permission denied"), "{message}");
        }
        other => panic!("expected a public update diagnostic, got {other:?}"),
    }
    assert!(matches!(
        issue_router_control_error(
            "update",
            "linear:T-1",
            IssueError::Api("Linear update failed: requested workflow state is unavailable".into())
        ),
        ControlError::FailedPrecondition(_)
    ));
    assert!(matches!(
        issue_router_control_error(
            "update",
            "linear:T-1",
            IssueError::Api("provider supplied arbitrary text".into())
        ),
        ControlError::Internal(_)
    ));
    assert!(matches!(
        issue_router_control_error("get", "linear:T-1", IssueError::Unsupported("get")),
        ControlError::InvalidArgument(_)
    ));
    assert!(matches!(
        issue_router_control_error(
            "update",
            "linear:T-1",
            IssueError::UnsupportedPatchFields(vec!["priority"])
        ),
        ControlError::InvalidArgument(_)
    ));
    assert!(matches!(
        issue_router_control_error("update", "linear:T-1", IssueError::EmptyPatch),
        ControlError::InvalidArgument(_)
    ));
    assert!(matches!(
        issue_router_control_error("get", "linear:T-1", IssueError::Parse("bad id".into())),
        ControlError::InvalidArgument(_)
    ));
    assert!(matches!(
        issue_router_control_error("get", "linear:T-1", IssueError::Policy("blocked")),
        ControlError::FailedPrecondition(_)
    ));
    assert!(matches!(
        issue_router_control_error("get", "linear:T-1", IssueError::NotConfigured),
        ControlError::Internal(_)
    ));
}

/// With a registered repo whose overlay yields NO tracker, every method
/// gets past confinement and reaches the router (so `Some(repo)` is
/// actually consumed, not just validated).
#[tokio::test]
async fn every_issues_method_applies_a_registered_repo_context() {
    let repo = crate::repo_issues::test_support::git_repo();
    let svc = service_with_registered(repo.path(), repo.path()).await;
    let r = Some(repo.path().to_str().unwrap());
    let filter = thegn_core::issue::IssueFilter::default();
    let patch = thegn_core::issue::IssuePatch::default();
    // The default config configures no tracker.
    assert!(matches!(
        svc.issues_list(&filter, r).await,
        Err(ControlError::Unimplemented(_))
    ));
    for e in [
        svc.issues_get("linear:T-1", r, None)
            .await
            .map(|_| ())
            .unwrap_err(),
        svc.issues_update("linear:T-1", &patch, r, None)
            .await
            .map(|_| ())
            .unwrap_err(),
        svc.issues_comment("linear:T-1", "hi", r, None)
            .await
            .unwrap_err(),
    ] {
        assert!(
            !matches!(e, ControlError::NotFound(ref m) if m.contains("not registered")),
            "registered repo must pass confinement: {e:?}"
        );
    }
}

#[test]
fn issues_list_cursor_is_opaque_bounded_and_scope_data_round_trips() {
    let state = IssueListCursor {
        version: 1,
        workspace: Some("/work/build-host-1/project".into()),
        accounts: vec![("linear".into(), "work".into())],
        filters: serde_json::json!({"statuses":["todo"],"query":"sandbox"}),
        config_digest: "digest".into(),
        positions: vec![IssueListAccountPosition {
            provider_cursor: Some("provider-next".into()),
            complete: false,
            seen_cursors: vec!["cursor-fingerprint".into()],
            pages_read: 1,
        }],
        incomplete: vec![],
        failures: vec![],
        traversal_index: 0,
        buffered: Vec::new(),
    };
    let encoded = issue_list_cursor_encode(&state).unwrap();
    assert!(!encoded.contains("provider-next"));
    assert!(encoded.len() <= ISSUE_LIST_CURSOR_MAX_BYTES);
    let decoded = issue_list_cursor_decode(&encoded).unwrap();
    assert_eq!(decoded.accounts, state.accounts);
    assert_eq!(decoded.positions, state.positions);
    let mut tampered = encoded.clone();
    tampered.pop();
    tampered.push(if encoded.ends_with('0') { '1' } else { '0' });
    assert!(matches!(
        issue_list_cursor_decode(&tampered),
        Err(ControlError::InvalidArgument(_))
    ));
    assert!(issue_list_cursor_decode("issues-v1.!").is_err());
    assert!(issue_list_cursor_decode(&"x".repeat(ISSUE_LIST_CURSOR_MAX_BYTES + 1)).is_err());
}

/// The cursor cap used to evict `HashMap::keys().next()`, an arbitrary
/// entry, so a token issued a moment ago could vanish while older ones
/// survived. It must evict the oldest.
#[test]
fn issue_list_cursor_cap_evicts_the_oldest_token() {
    let mut states: HashMap<String, (u64, &str)> = HashMap::new();
    for seq in 0..64_u64 {
        insert_issue_list_cursor_state(&mut states, format!("token-{seq}"), seq, "state", 8);
        assert!(states.len() <= 8);
    }
    let mut kept: Vec<u64> = states.values().map(|(seq, _)| *seq).collect();
    kept.sort_unstable();
    assert_eq!(kept, (56..64).collect::<Vec<_>>());
    assert!(states.contains_key("token-63"));
    assert!(!states.contains_key("token-55"));
}

/// A provider page larger than the room left in this reply used to be
/// drained whole with only `remaining` rows kept, so the excess vanished
/// instead of riding the cursor to the next page.
#[test]
fn take_buffered_issues_keeps_rows_past_the_limit_buffered() {
    let mut buffered = vec![1, 2, 3, 4, 5];
    assert_eq!(take_buffered_issues(&mut buffered, 2), vec![1, 2]);
    assert_eq!(buffered, vec![3, 4, 5]);
    assert_eq!(take_buffered_issues(&mut buffered, 0), Vec::<i32>::new());
    assert_eq!(buffered, vec![3, 4, 5]);
    assert_eq!(take_buffered_issues(&mut buffered, 10), vec![3, 4, 5]);
    assert!(buffered.is_empty());
}

#[test]
fn issues_list_cursor_filters_ignore_order_and_limit_but_keep_filter_values() {
    let first = thegn_core::issue::IssueFilter {
        statuses: vec![
            thegn_core::issue::IssueStatus::Todo,
            thegn_core::issue::IssueStatus::Backlog,
        ],
        labels: vec!["zebra".into(), "alpha".into()],
        limit: 5,
        ..Default::default()
    };
    let second = thegn_core::issue::IssueFilter {
        statuses: vec![
            thegn_core::issue::IssueStatus::Backlog,
            thegn_core::issue::IssueStatus::Todo,
        ],
        labels: vec!["alpha".into(), "zebra".into()],
        limit: 100,
        ..Default::default()
    };
    assert_eq!(
        normalized_issue_list_filters(&first).unwrap(),
        normalized_issue_list_filters(&second).unwrap()
    );
    let changed = thegn_core::issue::IssueFilter {
        query: Some("different".into()),
        ..second
    };
    assert_ne!(
        normalized_issue_list_filters(&first).unwrap(),
        normalized_issue_list_filters(&changed).unwrap()
    );
}

#[test]
fn issues_list_cursor_rejects_changed_workspace_accounts_and_filters() {
    let state = IssueListCursor {
        version: 1,
        workspace: Some("/work/project".into()),
        accounts: vec![
            ("linear".into(), "work".into()),
            ("jira".into(), "home".into()),
        ],
        filters: serde_json::json!({"query":"sandbox"}),
        config_digest: "digest".into(),
        positions: vec![
            IssueListAccountPosition {
                provider_cursor: None,
                complete: false,
                seen_cursors: Vec::new(),
                pages_read: 0,
            },
            IssueListAccountPosition {
                provider_cursor: None,
                complete: false,
                seen_cursors: Vec::new(),
                pages_read: 0,
            },
        ],
        incomplete: Vec::new(),
        failures: Vec::new(),
        traversal_index: 0,
        buffered: Vec::new(),
    };
    let accounts = vec![
        ("linear".into(), "work".into()),
        ("jira".into(), "home".into()),
    ];
    let filters = serde_json::json!({"query":"sandbox"});
    assert!(issue_list_cursor_scope_matches(
        &state,
        Some("/work/project"),
        &accounts,
        &filters,
        "digest"
    ));
    assert!(!issue_list_cursor_scope_matches(
        &state,
        Some("/work/other"),
        &accounts,
        &filters,
        "digest"
    ));
    assert!(!issue_list_cursor_scope_matches(
        &state,
        Some("/work/project"),
        &[
            ("linear".into(), "other".into()),
            ("jira".into(), "home".into()),
        ],
        &filters,
        "digest"
    ));
    assert!(!issue_list_cursor_scope_matches(
        &state,
        Some("/work/project"),
        &[
            ("jira".into(), "home".into()),
            ("linear".into(), "work".into()),
        ],
        &filters,
        "digest"
    ));
    assert!(!issue_list_cursor_scope_matches(
        &state,
        Some("/work/project"),
        &accounts,
        &serde_json::json!({"query":"different"}),
        "digest"
    ));
    assert!(!issue_list_cursor_scope_matches(
        &state,
        Some("/work/project"),
        &accounts,
        &filters,
        "changed-defaults"
    ));
    assert!(!issue_list_cursor_scope_matches(
        &state,
        Some("/work/project"),
        &[],
        &filters,
        "digest"
    ));
}

/// With no `[issues]` provider configured, the issue verbs answer
/// `Unimplemented` rather than pretending — the AI-free shell contract (the
/// row exists, the tracker simply is not wired).
#[tokio::test]
async fn issue_verbs_are_unimplemented_without_a_configured_tracker() {
    let (svc, _rx) = service(0);
    let filter = thegn_core::issue::IssueFilter::default();
    assert!(matches!(
        svc.issues_list(&filter, None).await,
        Err(ControlError::Unimplemented(_))
    ));
}
