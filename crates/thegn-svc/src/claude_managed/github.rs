//! GitHub-hosted repositories for Managed Agents sessions: the
//! `github_repository` session resource, the token it carries, and the branch
//! the agent pushes back.
//!
//! These are the client-layer pieces only. No config key selects them and no
//! worker adapter calls them yet.

use std::fmt;

use serde_json::{Value, json};
use thegn_core::worker::ResultArtifact;

use super::ManagedError;
use crate::worker::landing::{BRANCH_MEDIA_TYPE, valid_remote, worker_ref};

/// Wire field carrying the GitHub token, in a session resource and in a
/// resource update. Anything rendering a request body must redact it.
pub(crate) const TOKEN_FIELD: &str = "authorization_token";

const MOUNT_OP: &str = "mount github repository";

/// What a GitHub token's documented prefix says about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GithubTokenKind {
    /// A fine-grained personal access token (`github_pat_`).
    FineGrained,
    /// A classic personal access token (`ghp_`): it cannot be limited to one
    /// repository.
    Classic,
    /// An OAuth, GitHub App user or App installation token.
    OAuthOrApp,
    /// No recognized prefix.
    Unknown,
}

/// Classify a token by its prefix alone; no request is made.
pub fn classify_github_token(token: &str) -> GithubTokenKind {
    if token.starts_with("github_pat_") {
        GithubTokenKind::FineGrained
    } else if token.starts_with("ghp_") {
        GithubTokenKind::Classic
    } else if ["gho_", "ghu_", "ghs_"]
        .iter()
        .any(|prefix| token.starts_with(prefix))
    {
        GithubTokenKind::OAuthOrApp
    } else {
        GithubTokenKind::Unknown
    }
}

/// An admitted GitHub token. Classic personal access tokens are refused at
/// construction, so neither a mount nor a rotation can send one. The secret is
/// zeroized on drop and never rendered by `Debug`.
#[derive(Clone)]
pub struct GithubToken(zeroize::Zeroizing<String>);

impl GithubToken {
    /// Admit `token`, ignoring surrounding whitespace (a `file:` secret often
    /// ends in a newline).
    pub fn new(token: impl Into<String>) -> Result<Self, ManagedError> {
        let raw = zeroize::Zeroizing::new(token.into());
        let token = raw.trim();
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(invalid("read github token", "github_token is not a token"));
        }
        if classify_github_token(token) == GithubTokenKind::Classic {
            return Err(ManagedError::ClassicGithubToken);
        }
        Ok(Self(zeroize::Zeroizing::new(token.to_string())))
    }

    pub(crate) fn secret(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for GithubToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GithubToken(<redacted>)")
    }
}

/// A repository cloned into the session container at `branch`.
#[derive(Debug, Clone)]
pub struct GithubRepository {
    url: String,
    branch: String,
    mount_path: Option<String>,
    token: GithubToken,
}

impl GithubRepository {
    /// `url` must be `https://github.com/<owner>/<repo>` with no `.git`
    /// suffix, the only form the API accepts. That also keeps credentials
    /// embedded in a remote URL from being sent.
    pub fn new(
        url: impl Into<String>,
        branch: impl Into<String>,
        token: GithubToken,
    ) -> Result<Self, ManagedError> {
        let (url, branch) = (url.into(), branch.into());
        if !valid_repo_url(&url) {
            return Err(invalid(
                MOUNT_OP,
                "repository url must be https://github.com/<owner>/<repo> without .git",
            ));
        }
        if branch.is_empty() {
            return Err(invalid(MOUNT_OP, "branch is empty"));
        }
        Ok(Self {
            url,
            branch,
            mount_path: None,
            token,
        })
    }

    /// Clone into this directory under `/workspace` instead of the default
    /// `/workspace/<repo>`.
    #[must_use]
    pub fn mount_path(mut self, path: impl Into<String>) -> Self {
        self.mount_path = Some(path.into());
        self
    }

    /// The wire resource, for `SessionCreate::resources`. It carries the token
    /// in clear, so callers must not log it.
    pub fn to_value(&self) -> Value {
        let mut resource = json!({
            "type": "github_repository",
            "url": self.url,
            "checkout": {"type": "branch", "name": self.branch},
        });
        resource[TOKEN_FIELD] = json!(self.token.secret());
        if let Some(path) = &self.mount_path {
            resource["mount_path"] = json!(path);
        }
        resource
    }
}

/// The result artifact of a worker that pushed `thegn/<wt>` to the git remote
/// `remote`. Collect it with `worker::landing::land_artifact`, which fetches
/// the branch, checks that it descends from the base, and only fast-forwards.
pub fn github_result_artifact(remote: &str, wt: &str) -> Result<ResultArtifact, ManagedError> {
    // The artifact URI is `<remote>#<branch>`, split at the first `#`.
    if !valid_remote(remote) || remote.contains('#') || worker_ref(wt).is_none() {
        return Err(invalid(
            "collect github result",
            "remote or worktree name has unsupported characters",
        ));
    }
    let branch = format!("thegn/{wt}");
    Ok(ResultArtifact {
        uri: format!("{remote}#{branch}"),
        name: branch,
        media_type: BRANCH_MEDIA_TYPE.to_string(),
    })
}

fn valid_repo_url(url: &str) -> bool {
    let Some((owner, repo)) = url
        .strip_prefix("https://github.com/")
        .and_then(|rest| rest.split_once('/'))
    else {
        return false;
    };
    let segment = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    segment(owner) && segment(repo) && !repo.ends_with(".git")
}

fn invalid(operation: &str, message: &str) -> ManagedError {
    ManagedError::Api {
        operation: operation.to_string(),
        status: 0,
        kind: "invalid_input".to_string(),
        message: message.to_string(),
    }
}

/// Every GitHub token in a request body.
pub(crate) fn body_tokens(body: &Value) -> Vec<&str> {
    match body {
        Value::Object(map) => map
            .iter()
            .flat_map(|(key, value)| match value {
                Value::String(token) if key == TOKEN_FIELD => vec![token.as_str()],
                other => body_tokens(other),
            })
            .collect(),
        Value::Array(items) => items.iter().flat_map(body_tokens).collect(),
        _ => Vec::new(),
    }
}

/// Replace `secrets` in every string value of `value`.
pub(crate) fn redact_strings(value: &mut Value, secrets: &[&str]) {
    match value {
        Value::String(text) => {
            for secret in secrets.iter().filter(|s| !s.is_empty()) {
                if text.contains(secret) {
                    *text = text.replace(secret, "<redacted>");
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|v| redact_strings(v, secrets)),
        Value::Object(map) => map.values_mut().for_each(|v| redact_strings(v, secrets)),
        _ => {}
    }
}

/// `body` with its GitHub tokens redacted, for `Debug` output.
pub(crate) fn redacted_body(body: &Value) -> Value {
    let mut out = body.clone();
    redact_strings(&mut out, &body_tokens(body));
    out
}

#[cfg(test)]
#[path = "github_tests.rs"]
mod tests;
