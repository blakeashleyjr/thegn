use std::path::Path;

use serde_json::json;

use super::*;
use crate::claude_managed::Credential;
use crate::claude_managed::client::{
    AgentCreate, AgentRef, EnvironmentCreate, ManagedClient, SessionCreate, session_create,
    session_resources_update,
};
use crate::claude_managed::fake::{Failure, FakeApi};
use crate::worker::landing::{LandingOutcome, RejectionReason, land_artifact};

const URL: &str = "https://github.com/acme/widgets";

fn secret(tag: &str) -> String {
    format!("github_pat_{}", tag.repeat(8))
}

fn token(tag: &str) -> GithubToken {
    GithubToken::new(secret(tag)).unwrap()
}

fn repo(tag: &str) -> GithubRepository {
    GithubRepository::new(URL, "feature/x", token(tag)).unwrap()
}

#[test]
fn github_repository_resource_shape() {
    assert_eq!(
        repo("Old1").to_value(),
        json!({
            "type": "github_repository",
            "url": URL,
            "checkout": {"type": "branch", "name": "feature/x"},
            "authorization_token": secret("Old1"),
        })
    );
    assert_eq!(
        repo("Old1").mount_path("/workspace/w").to_value()["mount_path"],
        "/workspace/w"
    );
}

#[test]
fn repository_url_must_be_the_documented_form() {
    for bad in [
        "git@github.com:acme/widgets",
        "https://github.com/acme/widgets.git",
        "https://github.com/acme",
        "https://github.com/acme/widgets/tree/main",
        "https://user:pw@github.com/acme/widgets",
        "https://example.com/acme/widgets",
        "http://github.com/acme/widgets",
    ] {
        assert!(
            GithubRepository::new(bad, "main", token("Old1")).is_err(),
            "{bad}"
        );
    }
    assert!(GithubRepository::new(URL, "", token("Old1")).is_err());
}

/// The token must not reach `Debug` through the resource, the session spec or
/// the shaped request.
#[test]
fn github_repository_debug_redacts_token() {
    let repo = repo("Old1");
    let mut spec = SessionCreate::new(AgentRef::Latest("agent_1".into()), "env_1");
    spec.resources = vec![repo.to_value()];
    let create = session_create(&spec);
    let update = session_resources_update("sesn_1", "sesrsc_1", &token("Old1")).unwrap();
    for text in [
        format!("{repo:?}"),
        format!("{spec:?}"),
        format!("{create:?}"),
        format!("{update:?}"),
    ] {
        assert!(!text.contains(&secret("Old1")), "{text}");
        assert!(text.contains("<redacted>"), "{text}");
    }
    // Redaction is for display only: the wire body still carries the token.
    assert_eq!(
        create.body.unwrap()["resources"][0]["authorization_token"],
        json!(secret("Old1"))
    );
}

#[test]
fn resources_update_request_path_and_body() {
    let req = session_resources_update("sesn_1", "sesrsc_1", &token("New2")).unwrap();
    assert_eq!(format!("{:?}", req.method), "Post");
    assert_eq!(req.path_string(), "/v1/sessions/sesn_1/resources/sesrsc_1");
    assert_eq!(
        req.body,
        Some(json!({"authorization_token": secret("New2")}))
    );
}

#[test]
fn resources_update_refuses_bad_ids() {
    for bad in ["", "../x", "a/b", "a?b"] {
        assert!(session_resources_update(bad, "sesrsc_1", &token("New2")).is_err());
        assert!(session_resources_update("sesn_1", bad, &token("New2")).is_err());
    }
}

#[test]
fn classic_pat_is_detected() {
    let classic = format!("ghp_{}", "Ab1".repeat(12));
    assert_eq!(classify_github_token(&classic), GithubTokenKind::Classic);
    // Whitespace must not hide the prefix.
    for text in [classic.clone(), format!(" {classic}\n")] {
        assert_eq!(
            GithubToken::new(text).unwrap_err().to_string(),
            "claude-managed: github_token is a classic PAT; use a fine-grained token scoped to \
             Contents read/write on one repository"
        );
    }
}

#[test]
fn fine_grained_pat_is_accepted() {
    assert_eq!(
        classify_github_token(&secret("Old1")),
        GithubTokenKind::FineGrained
    );
    assert_eq!(
        GithubToken::new(format!("{}\n", secret("Old1")))
            .unwrap()
            .secret(),
        secret("Old1")
    );
    for prefix in ["gho_", "ghu_", "ghs_"] {
        assert_eq!(
            classify_github_token(&format!("{prefix}x")),
            GithubTokenKind::OAuthOrApp
        );
    }
    assert_eq!(classify_github_token("other"), GithubTokenKind::Unknown);
    for bad in ["", " \n", "two words"] {
        assert!(GithubToken::new(bad).is_err());
    }
}

/// A session on the fake with one mounted repository: `(client, session id,
/// resource id)`.
async fn mounted(fake: &FakeApi) -> (ManagedClient, String, String) {
    let client = fake.client(Credential::api_key("sk-ant-api03-TESTKEY"));
    let env = client
        .create_environment(&EnvironmentCreate {
            name: "thegn".into(),
            description: None,
            config: json!({"type": "cloud"}),
            metadata: Default::default(),
        })
        .await
        .unwrap();
    let agent = client
        .create_agent(&AgentCreate {
            name: "worker".into(),
            model: json!("test-model"),
            description: None,
            system: None,
            tools: vec![],
            mcp_servers: vec![],
            skills: vec![],
            metadata: Default::default(),
        })
        .await
        .unwrap();
    let mut spec = SessionCreate::new(AgentRef::Latest(agent.id), env.id);
    spec.resources = vec![repo("Old1").to_value()];
    let session = client.create_session(&spec).await.unwrap();
    let resource = &session.raw["resources"][0];
    assert_eq!(resource.get("authorization_token"), None);
    let resource_id = resource["id"].as_str().unwrap().to_string();
    (client, session.id, resource_id)
}

#[tokio::test]
async fn rotation_via_fake_updates_resource() {
    let fake = FakeApi::start().await;
    let (client, session, resource) = mounted(&fake).await;
    assert_eq!(fake.resource_token(&resource), Some(secret("Old1")));

    client
        .update_session_resource(&session, &resource, &token("New2"))
        .await
        .unwrap();
    assert_eq!(fake.resource_token(&resource), Some(secret("New2")));

    let err = client
        .update_session_resource(&session, "sesrsc_missing", &token("New2"))
        .await
        .unwrap_err();
    assert!(matches!(
        err.downcast_ref::<ManagedError>(),
        Some(ManagedError::NotFound { .. })
    ));
}

/// An API error that echoes the GitHub token is scrubbed, also where the
/// message cap would otherwise cut the token in half.
#[tokio::test]
async fn rotation_error_never_carries_the_github_token() {
    let fake = FakeApi::start().await;
    let (client, session, resource) = mounted(&fake).await;
    for padding in [0, 180] {
        fake.fail_next(
            "POST",
            &format!("/v1/sessions/{session}/resources"),
            Failure::Status {
                status: 400,
                kind: "invalid_request_error",
                message: format!("{}{} refused", "x".repeat(padding), secret("New2")),
            },
        );
        let err = client
            .update_session_resource(&session, &resource, &token("New2"))
            .await
            .unwrap_err();
        let text = format!("{err} {err:?}");
        assert!(!text.contains("github_pat_"), "{text}");
        assert!(text.contains("<redacted>"), "{text}");
    }
}

#[test]
fn github_result_artifact_refuses_ambiguous_names() {
    for (remote, wt) in [
        ("origin", ""),
        ("origin", "a/b"),
        ("origin", "a..b"),
        ("", "wt"),
        ("-x", "wt"),
        ("ori#gin", "wt"),
    ] {
        assert!(github_result_artifact(remote, wt).is_err(), "{remote} {wt}");
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = thegn_core::util::git_cmd(dir)
        .args([
            "-c",
            "user.name=Worker Test",
            "-c",
            "user.email=worker@example.test",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// A bare origin, the user's worktree and the agent's clone, all at `base`.
fn origin_and_clones(root: &Path) -> (std::path::PathBuf, std::path::PathBuf, String) {
    let (worktree, agent) = (root.join("worktree"), root.join("agent"));
    git(root, &["init", "--bare", "-b", "main", "origin.git"]);
    git(root, &["clone", "-q", "origin.git", "worktree"]);
    git(&worktree, &["checkout", "-q", "-B", "main"]);
    git(&worktree, &["commit", "-q", "--allow-empty", "-m", "base"]);
    git(&worktree, &["push", "-q", "origin", "main"]);
    git(root, &["clone", "-q", "origin.git", "agent"]);
    let base = git(&worktree, &["rev-parse", "HEAD"]);
    (worktree, agent, base)
}

#[test]
fn github_result_artifact_lands_via_remote_branch() {
    let root = tempfile::tempdir().unwrap();
    let (worktree, agent, base) = origin_and_clones(root.path());
    git(&agent, &["checkout", "-q", "-b", "thegn/wt-1"]);
    git(&agent, &["commit", "-q", "--allow-empty", "-m", "result"]);
    git(&agent, &["push", "-q", "origin", "thegn/wt-1"]);
    let result = git(&agent, &["rev-parse", "HEAD"]);

    let artifact = github_result_artifact("origin", "wt-1").unwrap();
    assert_eq!(artifact.uri, "origin#thegn/wt-1");
    let outcome = land_artifact(&worktree, "worker-1", &base, &artifact).unwrap();
    assert_eq!(
        outcome,
        LandingOutcome::FastForwarded {
            from: base,
            to: result.clone()
        }
    );
    assert_eq!(git(&worktree, &["rev-parse", "HEAD"]), result);
}

#[test]
fn pushed_branch_not_descending_from_base_is_rejected() {
    let root = tempfile::tempdir().unwrap();
    let (worktree, agent, base) = origin_and_clones(root.path());
    git(&agent, &["checkout", "-q", "--orphan", "thegn/wt-1"]);
    git(
        &agent,
        &["commit", "-q", "--allow-empty", "-m", "rewritten"],
    );
    git(&agent, &["push", "-q", "origin", "thegn/wt-1"]);

    let artifact = github_result_artifact("origin", "wt-1").unwrap();
    let error = land_artifact(&worktree, "worker-1", &base, &artifact).unwrap_err();
    assert_eq!(error.reason, RejectionReason::NotDescendant);
    assert_eq!(git(&worktree, &["rev-parse", "HEAD"]), base);
}
