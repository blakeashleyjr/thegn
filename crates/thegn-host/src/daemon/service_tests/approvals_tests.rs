use super::*;

#[tokio::test]
async fn approval_request_ignores_missing_checkout_when_a_lane_head_matches() {
    use thegn_core::issue::NewDispatch;
    use thegn_core::store::NotificationStore;

    #[expect(clippy::disallowed_methods)] // deterministic real-Git fixture, test only
    fn git(dir: &std::path::Path, args: &[&str]) -> Vec<u8> {
        let output = thegn_core::util::git_cmd(dir).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    let _state = isolated_state();
    let (svc, _) = service(0);
    let (_dir, path) = git_worktree();
    git(&path, &["config", "user.name", "Thegn Test"]);
    git(&path, &["config", "user.email", "thegn@example.invalid"]);
    std::fs::write(path.join("base.txt"), "base\n").unwrap();
    git(&path, &["add", "-A"]);
    git(&path, &["commit", "-q", "-m", "base"]);
    let head = String::from_utf8(git(&path, &["rev-parse", "HEAD"]))
        .unwrap()
        .trim()
        .to_owned();

    {
        let db = svc.db.lock().unwrap();
        db.put_agent_dispatch(NewDispatch {
            stage: Some("code"),
            ..NewDispatch::new("linear:THE-1", "/missing/checkout", "old-worker")
        })
        .unwrap();
        db.put_agent_dispatch(NewDispatch {
            stage: Some("code"),
            ..NewDispatch::new(
                "linear:THE-1",
                path.to_str().expect("UTF-8 temp path"),
                "worker",
            )
        })
        .unwrap();
    }

    let result = svc
        .approvals_request(serde_json::json!({
            "issue_id": "linear:THE-1",
            "stage": "code",
            "commit_sha": head,
            "worktree": path.to_string_lossy(),
            "reason": "ready"
        }))
        .await;
    assert!(
        result.is_ok(),
        "matching readable lane should accept request: {result:?}"
    );
}

#[tokio::test]
async fn overview_get_uses_configured_zero_approval_ttl() {
    use thegn_core::pipeline_approval::Approval;
    use thegn_core::store::NotificationStore;

    let _state = isolated_state();
    let mut config = thegn_core::config::Config::default();
    config.pipeline.supervisor.approval_ttl_secs = 0;
    let (svc, _) = service_with_config(0, config);
    let now_ms = thegn_core::util::now_ms();
    let sha = "4babb0901f2c3d4e5f60718293a4b5c6d7e8f901";
    svc.with_db(move |db| {
        db.put_notification(
            "agent_attention",
            &thegn_core::approval_request::source_ref("linear:THE-1", "code", sha),
            "Approval requested",
            "",
        )?;
        db.grant_approval(&Approval {
            issue_id: "linear:THE-1".into(),
            stage: "code".into(),
            commit_sha: sha.into(),
            approver: "owner".into(),
            note: None,
            granted_at_ms: now_ms - 2 * 86_400_000,
            expires_at_ms: None,
            revoked_at_ms: None,
        })?;
        Ok(())
    })
    .await
    .unwrap();

    let reply = svc.overview_get(serde_json::json!({})).await.unwrap();
    assert!(reply["approvals_pending"].as_array().unwrap().is_empty());
}
