//! Audit records emitted for mutations and refusals.

use super::*;

/// Regression (THE-3416): install the shared dispatch registry before a
/// different thread registers an audit callsite, then ensure the capture sees
/// a later event after rebuilding the interest cache.
#[test]
fn audit_capture_survives_callsite_registered_on_another_thread() {
    fn emit() {
        tracing::info!(target: "thegn::control::audit", probe = "the-3416");
    }
    audit_capture::prepare_registry();
    std::thread::spawn(emit).join().unwrap();
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    emit();
    let recs = captured.records();
    assert_eq!(recs.len(), 1, "{recs:?}");
    assert_eq!(recs[0].get("probe").map(String::as_str), Some("the-3416"));
}

/// THE-3418: an audit callsite first reached by a parallel test thread that has
/// no capture must still deliver to this thread's capture. Without the
/// keep-alive dispatcher in `audit_capture::install`, the other thread caches
/// `never` for the callsite and the record below is silently dropped.
#[test]
fn audit_capture_survives_a_callsite_first_hit_on_another_thread() {
    let captured = audit_capture::Captured::default();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let mut emitter = None;
    let _guard = audit_capture::install_with_setup(&captured, || {
        emitter = Some(std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            crate::control::http::audit_lead_refusal(
                "pairing",
                "test",
                thegn_core::control::Verb::OpenSession,
                "worktree",
            );
        }));
        started_rx.recv().unwrap();
    });
    // The other thread hit the callsite first, with no capture of its own; the
    // capture is thread-local, so only this thread's record lands in it.
    emitter.unwrap().join().unwrap();
    crate::control::http::audit_lead_refusal(
        "pairing",
        "test",
        thegn_core::control::Verb::OpenSession,
        "worktree",
    );
    let recs = captured.records();
    assert_eq!(recs.len(), 1, "{recs:?}");
    assert_eq!(
        recs[0].get("outcome").map(String::as_str),
        Some("lead_confined")
    );
}

/// Every mutating control call, the network-reaching exec-scoped preview fetch,
/// and every scope rejection emits one structured audit record on
/// `thegn::control::audit`, naming the caller, capability, resource and outcome
/// — never a secret.
#[tokio::test]
async fn mutating_calls_and_rejections_emit_audit_records() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);

    let r = rig(false);
    let git = token(&r, "git");
    // git.commit with git scope → an ok record naming the worktree ("/w").
    assert_eq!(
        call(&r, "POST", "/v1/git/commit", Some(&git)).await,
        StatusCode::OK
    );
    // sessions.input with git (lacks write) → a no_scope record.
    assert_eq!(
        call(&r, "POST", "/v1/sessions/s1/input", Some(&git)).await,
        StatusCode::FORBIDDEN
    );
    // A read GET emits nothing (not a mutating verb, and it authorized).
    let read = token(&r, "read");
    assert_eq!(
        call(&r, "GET", "/v1/sessions", Some(&read)).await,
        StatusCode::OK
    );
    let exec = token(&r, "exec");
    assert_eq!(
        call(&r, "POST", "/v1/preview/fetch", Some(&exec)).await,
        StatusCode::OK
    );

    let recs = captured.records();
    let ok = recs.iter().find(|m| {
        m.get("capability").map(String::as_str) == Some("git.commit")
            && m.get("outcome").map(String::as_str) == Some("ok")
    });
    let ok = ok.expect("git.commit ok record");
    assert_eq!(ok.get("resource").map(String::as_str), Some("/w"));
    assert!(ok.contains_key("pairing_id"));
    assert!(recs.iter().any(|m| {
        m.get("capability").map(String::as_str) == Some("sessions.input")
            && m.get("outcome").map(String::as_str) == Some("no_scope")
    }));
    assert!(recs.iter().any(|m| {
        m.get("capability").map(String::as_str) == Some("preview.fetch")
            && m.get("outcome").map(String::as_str) == Some("ok")
    }));
    // A read GET produced no record.
    assert!(
        !recs
            .iter()
            .any(|m| m.get("capability").map(String::as_str) == Some("sessions.list")),
        "read verbs are not audited: {recs:?}"
    );
    // No record carries a token secret (only the public pairing id half).
    for m in &recs {
        for v in m.values() {
            // THE-3419: check every bearer this test used, and the secret
            // prefix anywhere in a value, not only at its start.
            assert!(!v.contains(&git), "audit record leaked a token: {m:?}");
            assert!(!v.contains(&read), "audit record leaked a token: {m:?}");
            assert!(!v.contains("tgc1_"), "audit record leaked a token: {m:?}");
        }
    }
}

/// A queued pull request is audited with its number, so the trail says WHICH
/// PR a remote token queued, not just which worktree.
#[tokio::test]
async fn pr_queue_add_audit_names_the_pull_request() {
    let captured = audit_capture::Captured::default();
    let _guard = tracing::subscriber::set_default(audit_capture::AuditSubscriber(captured.clone()));
    let r = rig(false);
    let git = token(&r, "git");
    let (status, _) = post_json(
        &r,
        "/v1/pr_queue/add",
        &git,
        serde_json::json!({"worktree": "/w", "pr": 42}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = post_json(
        &r,
        "/v1/pr_queue/add",
        &git,
        serde_json::json!({"worktree": "/w"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let resources: Vec<String> = captured
        .records()
        .iter()
        .filter(|m| m.get("capability").map(String::as_str) == Some("pr_queue.add"))
        .filter_map(|m| m.get("resource").cloned())
        .collect();
    assert_eq!(resources, ["/w#42", "/w"]);
}

#[test]
fn agent_hook_source_extracts_worktree_for_audit_attribution() {
    assert_eq!(
        crate::control::agent_hook_worktree("agent-hook:claude@/work/tree"),
        Some("/work/tree")
    );
    assert_eq!(
        crate::control::agent_hook_worktree("agent-hook:claude"),
        None
    );
    assert_eq!(crate::control::agent_hook_worktree("api"), None);
}

/// Regression (HUNT2-bug-svc-11): an agent name may hold an `@`, so the
/// delimiter is an `@` in the agent-name portion followed by an absolute
/// worktree path; a relative path keeps the legacy first-`@` split.
#[test]
fn agent_hook_source_with_an_at_in_the_agent_name_keeps_the_whole_worktree() {
    assert_eq!(
        crate::control::agent_hook_worktree("agent-hook:claude@work@/work/tree"),
        Some("/work/tree")
    );
    // An `@` inside the worktree path stays part of the path.
    assert_eq!(
        crate::control::agent_hook_worktree("agent-hook:claude@/work/a@/b"),
        Some("/work/a@/b")
    );
    // A `/` or `@/` inside a legacy relative path is not a delimiter.
    assert_eq!(
        crate::control::agent_hook_worktree("agent-hook:claude@relative/dir@/child"),
        Some("relative/dir@/child")
    );
    // A Windows absolute path is split at its opening `@`, not a later `@/`.
    assert_eq!(
        crate::control::agent_hook_worktree("agent-hook:claude@C:/work/a@/b"),
        Some("C:/work/a@/b")
    );
    // An agent name may hold `@` before either Windows path spelling.
    assert_eq!(
        crate::control::agent_hook_worktree("agent-hook:claude@work@C:/work/tree"),
        Some("C:/work/tree")
    );
    assert_eq!(
        crate::control::agent_hook_worktree("agent-hook:claude@work@C:\\work\\tree"),
        Some("C:\\work\\tree")
    );
    // No absolute path after an `@`: the legacy first-`@` split still applies.
    assert_eq!(
        crate::control::agent_hook_worktree("agent-hook:claude@relative"),
        Some("relative")
    );
    assert_eq!(
        crate::control::agent_hook_worktree("agent-hook:claude@"),
        Some("")
    );
}

/// Regression (THE-3416): HTTP mutating handlers whose target is in the body
/// or path audit that resource instead of an empty one.
#[tokio::test]
async fn http_mutating_handlers_audit_their_target_resource() {
    use thegn_core::control::Verb;

    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);

    let r = rig(false);
    let admin = token(&r, "admin");
    let cases = [
        (
            Verb::WorktreeCreate,
            "/v1/worktrees",
            r#"{"repo":"/repo-a","branch":"feature-a"}"#,
            "/repo-a",
        ),
        (
            Verb::FolderAssign,
            "/v1/worktrees/folder",
            r#"{"worktree":"/w-folder","folder":"Agents"}"#,
            "/w-folder",
        ),
        (
            Verb::ZoneAssign,
            "/v1/zones/assign",
            r#"{"repo":"/repo-z","zone":"z"}"#,
            "/repo-z",
        ),
        (
            Verb::ToolsRun,
            "/v1/tools/run",
            r#"{"name":"t","worktree":"/w-tool"}"#,
            "/w-tool",
        ),
        (
            Verb::NotifyPush,
            "/v1/notify",
            r#"{"title":"hook","body":"","source":"agent-hook:claude@/w-hook"}"#,
            "/w-hook",
        ),
        (
            Verb::NotifyPush,
            "/v1/notify",
            r#"{"title":"cli","body":"","source":"pipeline","worktree":"/w-cli"}"#,
            "/w-cli",
        ),
        (
            Verb::NotifyPush,
            "/v1/notify",
            r#"{"title":"ordinary","body":""}"#,
            "",
        ),
        (
            Verb::RecordSession,
            "/v1/sessions/s9/record",
            r#"{"op":"start"}"#,
            "s9",
        ),
        (
            Verb::DispatchesSetStatus,
            "/v1/dispatches/7/status",
            r#"{"status":"running"}"#,
            "7",
        ),
    ];
    for (_, path, body, _) in cases {
        let request = Request::builder()
            .method("POST")
            .uri(path)
            .header("authorization", format!("Bearer {admin}"))
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        // The outcome of the API call is irrelevant; the audit record is
        // emitted at authorization time.
        router(r.state.clone()).oneshot(request).await.unwrap();
    }
    let recs = captured.records();
    for (verb, path, _, resource) in cases {
        // Both notify cases share one capability; checked in order below.
        if verb == Verb::NotifyPush {
            continue;
        }
        assert_eq!(
            audit_resource(&recs, verb, "ok").as_deref(),
            Some(resource),
            "{path}: {recs:?}"
        );
    }
    assert_eq!(
        audit_resources(&recs, Verb::NotifyPush, "ok"),
        vec!["/w-hook".to_string(), "/w-cli".to_string(), "".to_string()],
        "agent-hook, explicit-worktree, and ordinary notifications: {recs:?}"
    );
}

/// Branch-only worktree creation deliberately leaves the audit resource empty
/// when `repo` is omitted; the daemon still resolves its current repository.
#[tokio::test]
async fn http_branch_only_worktree_create_keeps_empty_audit_resource() {
    use thegn_core::control::Verb;

    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    let admin = token(&r, "admin");
    let request = Request::builder()
        .method("POST")
        .uri("/v1/worktrees")
        .header("authorization", format!("Bearer {admin}"))
        .header("content-type", "application/json")
        .body(Body::from(r#"{"branch":"feature-default-repo"}"#))
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        r.api.calls(),
        ["worktree_create:None:None:Some(\"feature-default-repo\")"]
    );
    assert_eq!(
        audit_resource(&captured.records(), Verb::WorktreeCreate, "ok").as_deref(),
        Some("")
    );
}

/// Rejected requests replace an oversized audit resource with the fixed marker
/// even when the parsed request target is much larger than normal.
#[tokio::test]
async fn http_unauthorized_oversized_target_is_bounded_in_audit() {
    use thegn_core::control::Verb;

    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    let huge_target = "x".repeat(300_000);
    let body = serde_json::json!({ "worktree": huge_target, "folder": "Agents" }).to_string();
    let request = Request::builder()
        .method("POST")
        .uri("/v1/worktrees/folder")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let resource = audit_resource(&captured.records(), Verb::FolderAssign, "unauthorized")
        .expect("unauthorized audit resource");
    assert_eq!(resource, thegn_core::control_audit::OVERSIZED_TARGET_MARKER);
    assert!(resource.len() <= thegn_core::control_audit::MAX_AUDIT_TARGET_BYTES);
}

/// Regression: the idempotency middleware denies a keyed under-scoped call
/// before the handler runs, so the middleware itself must emit the one
/// `no_scope` audit record instead of passing a no-op sink.
#[tokio::test]
async fn keyed_no_scope_refusal_is_audited_once() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    let read = token(&r, "read");

    let request = Request::builder()
        .method("POST")
        .uri("/v1/actions/invoke")
        .header("authorization", format!("Bearer {read}"))
        .header("content-type", "application/json")
        .header("idempotency-key", "AbCdEfGhIjKlMnOpQrStUv")
        .body(Body::from(r#"{"id":"git-fetch"}"#))
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let request = Request::builder()
        .method("POST")
        .uri("/v1/worktrees")
        .header("authorization", format!("Bearer {read}"))
        .header("content-type", "application/json")
        .header("idempotency-key", "AbCdEfGhIjKlMnOpQrStUv")
        .body(Body::from(r#"{"branch":"feature","repo":"/r"}"#))
        .unwrap();
    let response = router(r.state.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let recs = captured.records();
    let actions: Vec<_> = recs
        .iter()
        .filter(|m| {
            m.get("capability").map(String::as_str) == Some("actions.invoke")
                && m.get("outcome").map(String::as_str) == Some("no_scope")
        })
        .collect();
    assert_eq!(actions.len(), 1, "{recs:?}");
    assert_eq!(
        actions[0].get("resource").map(String::as_str),
        Some("git-fetch")
    );
    let creates: Vec<_> = recs
        .iter()
        .filter(|m| {
            m.get("capability").map(String::as_str) == Some("worktrees.create")
                && m.get("outcome").map(String::as_str) == Some("no_scope")
        })
        .collect();
    assert_eq!(creates.len(), 1, "{recs:?}");
    assert!(r.api.calls().is_empty(), "{:?}", r.api.calls());
}

/// HUNT-svc-10: the audit record of a mutating call names its target
/// resource (control-plane spec, "Mutating control calls emit audit
/// records"). `sessions.record` and the dispatch status/report/note verbs
/// carry the target in the path but emitted an empty `resource`.
#[tokio::test]
async fn path_targeted_mutations_name_their_resource_in_the_audit_record() {
    let captured = audit_capture::Captured::default();
    let _guard = audit_capture::install(&captured);
    let r = rig(false);
    let admin = token(&r, "admin");
    let cases = [
        (
            "/v1/sessions/s7/record",
            r#"{"op":"status"}"#,
            "sessions.record",
            "s7",
        ),
        (
            "/v1/dispatches/42/status",
            r#"{"status":"running"}"#,
            "dispatches.set_status",
            "42",
        ),
        (
            "/v1/dispatches/43/report",
            r#"{"text":"t","token":"k"}"#,
            "dispatches.report",
            "43",
        ),
        (
            "/v1/dispatches/44/note",
            r#"{"text":"t","token":"k"}"#,
            "dispatches.note",
            "44",
        ),
    ];
    for (path, body, _, _) in cases {
        let req = Request::builder()
            .method("POST")
            .uri(path)
            .header("authorization", format!("Bearer {admin}"))
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        router(r.state.clone()).oneshot(req).await.unwrap();
    }
    let recs = captured.records();
    for (_, _, capability, target) in cases {
        let rec = recs
            .iter()
            .find(|m| {
                m.get("capability").map(String::as_str) == Some(capability)
                    && m.get("outcome").map(String::as_str) == Some("ok")
            })
            .unwrap_or_else(|| panic!("{capability} audit record: {recs:?}"));
        assert_eq!(
            rec.get("resource").map(String::as_str),
            Some(target),
            "{capability}"
        );
    }
}
