//! The repository identities used by every pull-request lookup.
//!
//! Git has three different notions of a remote for a checked-out branch: the
//! repository cloned as `origin`, the branch's merge remote, and the remote
//! which receives its pushes.  Resolving those independently at each provider
//! call made fork checkouts especially easy to misidentify.  This module
//! captures the complete scope once, before a provider request, and callers
//! carry that value through number resolution and the subsequent fetch.

use super::ForgeError;
use super::model::{ForgeRepoIdentity, repo_identity_from_remote_url};
use crate::remote::GitLoc;

/// The repository scope captured for one checkout operation.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ForgeCheckoutScope {
    pub origin: ForgeRepoIdentity,
    pub base: ForgeRepoIdentity,
    pub head: ForgeRepoIdentity,
    pub branch: String,
}

/// Capture branch, origin, merge-base, and push-head repository identity from
/// one worktree. Missing branch configuration keeps the historical `origin`
/// default; a configured remote which cannot be read or parsed is an explicit
/// configuration error and is never silently replaced with `origin`.
///
/// A LOCAL worktree answers from a memo keyed on every input this reads (config
/// files and their includes, HEAD and the refs its short name could be ambiguous
/// with; see [`crate::git_memo::checkout_fingerprint`]) -- hydration asks several
/// times per tick, each time forking `rev-parse` and up to a dozen `remote
/// get-url` / `config --get` (THE-718). Only a deterministic answer is stored; a
/// `git` that could not be spawned is not.
pub fn checkout_scope(loc: &GitLoc) -> Result<ForgeCheckoutScope, ForgeError> {
    type Memo = crate::git_memo::Memo<Result<ForgeCheckoutScope, ForgeError>>;
    static MEMO: std::sync::Mutex<Option<Memo>> = std::sync::Mutex::new(None);
    let GitLoc::Local(dir) = loc else {
        return checkout_scope_uncached(loc, &std::cell::Cell::new(false));
    };
    let fp = crate::git_memo::checkout_fingerprint(dir, &|k| std::env::var(k).ok());
    crate::git_memo::memoised_checked(&MEMO, 256, dir, fp, || {
        let transient = std::cell::Cell::new(false);
        let r = checkout_scope_uncached(loc, &transient);
        (r, !transient.get())
    })
}

/// `git -C <loc> <args>` trimmed stdout, `None` on a non-zero exit or empty
/// output; flags `transient` when git could not even be run.
fn out(loc: &GitLoc, args: &[&str], transient: &std::cell::Cell<bool>) -> Option<String> {
    match loc.git_command(args).output() {
        Err(_) => {
            transient.set(true);
            None
        }
        Ok(o) if !o.status.success() => None,
        Ok(o) => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            (!s.is_empty()).then_some(s)
        }
    }
}

fn checkout_scope_uncached(
    loc: &GitLoc,
    transient: &std::cell::Cell<bool>,
) -> Result<ForgeCheckoutScope, ForgeError> {
    // `--abbrev-ref` prints `heads/<branch>` when a tag shares the branch's
    // name, so read the full ref and strip `refs/heads/` ourselves. A detached
    // HEAD prints `HEAD`, which `scope_for_branch` rejects as before.
    let full = out(
        loc,
        &["rev-parse", "--symbolic-full-name", "HEAD"],
        transient,
    )
    .ok_or(ForgeError::NotConfigured("checkout branch".into()))?;
    let full = full.trim();
    let branch = full.strip_prefix("refs/heads/").unwrap_or(full);
    scope_for_branch(loc, branch, transient)
}

/// Capture repository scope for an explicitly named branch. This is used by
/// branch cleanup/browser actions whose requested branch can differ from the
/// worktree's current branch; current-status callers use [`checkout_scope`].
pub fn checkout_scope_for_branch(
    loc: &GitLoc,
    branch: &str,
) -> Result<ForgeCheckoutScope, ForgeError> {
    scope_for_branch(loc, branch, &std::cell::Cell::new(false))
}

fn scope_for_branch(
    loc: &GitLoc,
    branch: &str,
    transient: &std::cell::Cell<bool>,
) -> Result<ForgeCheckoutScope, ForgeError> {
    if branch.is_empty() || branch == "HEAD" || has_control(branch) {
        return Err(ForgeError::NoPr);
    }

    let origin = remote_identity(loc, "origin", false, "origin repository", transient)?;
    let branch_remote = configured_remote(loc, &format!("branch.{branch}.remote"), transient);
    let base_remote = branch_remote
        .as_deref()
        .map(local_remote)
        .unwrap_or_else(|| "origin".to_string());
    let base = remote_identity(loc, &base_remote, false, "base repository", transient)?;

    let push_remote = push_remote_name(branch, branch_remote, |key| {
        configured_remote(loc, key, transient)
    });
    let head = remote_identity(loc, &push_remote, true, "push repository", transient)?;

    if !origin.host.eq_ignore_ascii_case(&base.host)
        || !origin.host.eq_ignore_ascii_case(&head.host)
    {
        return Err(ForgeError::NotConfigured(
            "checkout repositories use different hosts".into(),
        ));
    }

    Ok(ForgeCheckoutScope {
        origin,
        base,
        head,
        branch: branch.to_string(),
    })
}

fn configured_remote(loc: &GitLoc, key: &str, transient: &std::cell::Cell<bool>) -> Option<String> {
    let output = match loc.git_command(&["config", "--get", key]).output() {
        Ok(o) => o,
        Err(_) => {
            transient.set(true);
            return None;
        }
    };
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The push remote for `branch`: `branch.<b>.pushRemote`, then
/// `remote.pushDefault`, then the already-read `branch.<b>.remote`, then
/// `origin`. `lookup` reads one git config key; the merge remote is passed in
/// rather than looked up again, because every lookup forks `git` (an SSH round
/// trip for a remote worktree, whose scope is not memoised).
fn push_remote_name(
    branch: &str,
    branch_remote: Option<String>,
    mut lookup: impl FnMut(&str) -> Option<String>,
) -> String {
    lookup(&format!("branch.{branch}.pushRemote"))
        .or_else(|| lookup("remote.pushDefault"))
        .or(branch_remote)
        .map(|remote| local_remote(&remote))
        .unwrap_or_else(|| "origin".to_string())
}

fn local_remote(remote: &str) -> String {
    if remote == "." {
        "origin".to_string()
    } else {
        remote.to_string()
    }
}

fn remote_identity(
    loc: &GitLoc,
    remote: &str,
    push: bool,
    what: &'static str,
    transient: &std::cell::Cell<bool>,
) -> Result<ForgeRepoIdentity, ForgeError> {
    if remote.is_empty() || has_control(remote) {
        return Err(ForgeError::NotConfigured(what.into()));
    }
    let url = if push {
        out(loc, &["remote", "get-url", "--push", remote], transient)
    } else {
        out(loc, &["remote", "get-url", remote], transient)
    };
    // Like git, a `branch.*.remote` / `pushRemote` / `remote.pushDefault` value
    // that names no configured remote is itself a URL (`gh pr checkout` writes
    // the fork's URL as `pushRemote`). Only a value that parses as a supported
    // remote URL is accepted; anything else stays an explicit error.
    let url = match url {
        Some(url) => url,
        None if repo_identity_from_remote_url(remote).is_some() => {
            direct_remote_url(loc, remote, push, transient)
                .ok_or(ForgeError::NotConfigured(what.into()))?
        }
        None => return Err(ForgeError::NotConfigured(what.into())),
    };
    repo_identity_from_remote_url(url.trim()).ok_or(ForgeError::NotConfigured(what.into()))
}

/// Apply the URL rewrite rules Git uses for a direct (non-remote) URL. A push
/// takes the longest matching `url.<base>.pushInsteadOf` first; otherwise (and
/// for fetch) `ls-remote --get-url` applies `insteadOf`. `remote get-url`
/// cannot be used: Git ignores a remote defined only by `-c`.
fn direct_remote_url(
    loc: &GitLoc,
    url: &str,
    push: bool,
    transient: &std::cell::Cell<bool>,
) -> Option<String> {
    if push
        && let Some(rules) = out(
            loc,
            &["config", "--get-regexp", r"^url\..*\.pushinsteadof$"],
            transient,
        )
    {
        let best = rules
            .lines()
            .filter_map(|line| {
                let (key, prefix) = line.split_once(' ')?;
                let base = key.strip_prefix("url.")?.strip_suffix(".pushinsteadof")?;
                let rest = url.strip_prefix(prefix)?;
                Some((prefix.len(), format!("{base}{rest}")))
            })
            .max_by_key(|(len, _)| *len);
        if let Some((_, rewritten)) = best {
            return Some(rewritten);
        }
    }
    out(loc, &["ls-remote", "--get-url", url], transient)
}

fn has_control(value: &str) -> bool {
    value.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::{ForgeCheckoutScope, checkout_scope, local_remote, push_remote_name};
    use crate::forge::model::ForgeRepoIdentity;
    use crate::remote::GitLoc;
    use std::path::Path;

    fn git(dir: &Path, args: &[&str]) {
        // Never inherit the developer's signing config. With `commit.gpgSign =
        // true` in a real ~/.gitconfig these fixtures block on gpg-agent and
        // fail ~60s later, so the suite passes or fails depending on whether a
        // passphrase happens to be cached — which is exactly how this reached
        // the merge gate green from one machine and red from another.
        let status = crate::util::git_cmd(dir)
            .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed: {status}");
    }

    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["config", "user.name", "scope-test"]);
        git(
            dir.path(),
            &["config", "user.email", "scope@example.invalid"],
        );
        std::fs::write(dir.path().join("README"), "scope\n").unwrap();
        git(dir.path(), &["add", "README"]);
        git(dir.path(), &["commit", "-qm", "scope"]);
        dir
    }

    #[test]
    fn local_branch_remote_maps_to_origin() {
        assert_eq!(local_remote("."), "origin");
        assert_eq!(local_remote("upstream"), "upstream");
    }

    /// Push-remote resolution reuses the merge remote already read for the
    /// base instead of forking `git config --get branch.<b>.remote` a second
    /// time, while keeping git's precedence.
    #[test]
    fn push_remote_reuses_branch_remote_without_a_second_lookup() {
        let mut asked: Vec<String> = Vec::new();
        let push = push_remote_name("topic", Some("upstream".into()), |key| {
            asked.push(key.to_string());
            None
        });
        assert_eq!(push, "upstream");
        assert_eq!(
            asked,
            ["branch.topic.pushRemote", "remote.pushDefault"],
            "branch.topic.remote must not be looked up again"
        );

        // Precedence: pushRemote, then pushDefault, then the merge remote.
        let push = push_remote_name("topic", Some("upstream".into()), |key| {
            (key == "remote.pushDefault").then(|| "fork".to_string())
        });
        assert_eq!(push, "fork");
        let push = push_remote_name("topic", Some("upstream".into()), |key| {
            (key == "branch.topic.pushRemote").then(|| ".".to_string())
        });
        assert_eq!(push, "origin", "a local `.` push remote maps to origin");
        assert_eq!(push_remote_name("topic", None, |_| None), "origin");
    }

    #[test]
    fn scope_is_lossless_and_serializable() {
        let scope = ForgeCheckoutScope {
            origin: ForgeRepoIdentity {
                host: "github.example".into(),
                path: "user/fork".into(),
            },
            base: ForgeRepoIdentity {
                host: "github.example".into(),
                path: "org/base".into(),
            },
            head: ForgeRepoIdentity {
                host: "github.example".into(),
                path: "user/fork".into(),
            },
            branch: "123".into(),
        };
        let json = serde_json::to_string(&scope).expect("scope serializes");
        assert_eq!(
            serde_json::from_str::<ForgeCheckoutScope>(&json).unwrap(),
            scope
        );
    }

    #[test]
    fn captures_numeric_branch_fork_base_and_push_remote_precedence() {
        let dir = fixture();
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
        let scope = checkout_scope(&GitLoc::Local(dir.path().to_path_buf())).unwrap();
        assert_eq!(scope.branch, "123");
        assert_eq!(scope.origin.path, "user/fork");
        assert_eq!(scope.base.path, "org/base");
        assert_eq!(scope.head.path, "user/fork");
    }

    #[test]
    fn explicit_invalid_push_remote_is_not_replaced_by_origin() {
        let dir = fixture();
        git(dir.path(), &["branch", "-M", "topic"]);
        git(
            dir.path(),
            &["remote", "add", "origin", "https://github.com/org/base.git"],
        );
        git(
            dir.path(),
            &["config", "branch.topic.pushRemote", "missing"],
        );
        let result = checkout_scope(&GitLoc::Local(dir.path().to_path_buf()));
        assert!(matches!(
            &result,
            Err(crate::forge::ForgeError::NotConfigured(message))
                if message.as_ref() == "push repository"
        ));
    }

    /// `gh pr checkout` of a fork PR that allows maintainer edits records the
    /// fork's URL (not a remote name) as `branch.<b>.pushRemote`; git pushes
    /// there, so it is the head identity rather than a configuration error.
    #[test]
    fn push_remote_configured_as_url_is_the_head_identity() {
        let dir = fixture();
        git(dir.path(), &["branch", "-M", "pr-7"]);
        git(
            dir.path(),
            &["remote", "add", "origin", "https://github.com/org/base.git"],
        );
        git(dir.path(), &["config", "branch.pr-7.remote", "origin"]);
        git(
            dir.path(),
            &[
                "config",
                "branch.pr-7.pushRemote",
                "https://github.com/user/fork.git",
            ],
        );
        let scope = checkout_scope(&GitLoc::Local(dir.path().to_path_buf())).unwrap();
        assert_eq!(scope.base.path, "org/base");
        assert_eq!(scope.head.path, "user/fork");
        // A URL on another host is still refused by the same-host check.
        git(
            dir.path(),
            &[
                "config",
                "branch.pr-7.pushRemote",
                "git@gitlab.example:user/fork.git",
            ],
        );
        assert!(checkout_scope(&GitLoc::Local(dir.path().to_path_buf())).is_err());
    }

    #[test]
    fn direct_push_url_uses_git_push_rewrites_for_identity_and_host_check() {
        let dir = fixture();
        git(dir.path(), &["branch", "-M", "pr-7"]);
        git(
            dir.path(),
            &["remote", "add", "origin", "https://github.com/org/base.git"],
        );
        git(
            dir.path(),
            &[
                "config",
                "branch.pr-7.pushRemote",
                "https://github.com/user/fork.git",
            ],
        );
        git(
            dir.path(),
            &[
                "config",
                "url.https://github.com/actual/.pushInsteadOf",
                "https://github.com/user/",
            ],
        );

        let loc = GitLoc::Local(dir.path().to_path_buf());
        let scope = checkout_scope(&loc).unwrap();
        assert_eq!(scope.head.path, "actual/fork");

        git(
            dir.path(),
            &[
                "config",
                "--unset-all",
                "url.https://github.com/actual/.pushInsteadOf",
            ],
        );
        git(
            dir.path(),
            &[
                "config",
                "url.https://gitlab.example/actual/.pushInsteadOf",
                "https://github.com/user/",
            ],
        );
        let result = checkout_scope(&loc);
        assert!(matches!(
            result,
            Err(crate::forge::ForgeError::NotConfigured(message))
                if message.as_ref() == "checkout repositories use different hosts"
        ));
    }

    #[test]
    fn separate_push_url_is_the_head_identity_and_origin_tracking_is_base() {
        let dir = fixture();
        git(dir.path(), &["branch", "-M", "topic"]);
        git(
            dir.path(),
            &["remote", "add", "origin", "https://github.com/org/base.git"],
        );
        git(
            dir.path(),
            &[
                "remote",
                "set-url",
                "--push",
                "origin",
                "git@github.com:user/fork.git",
            ],
        );
        git(dir.path(), &["config", "branch.topic.remote", "origin"]);
        let scope = checkout_scope(&GitLoc::Local(dir.path().to_path_buf())).unwrap();
        assert_eq!(scope.base.path, "org/base");
        assert_eq!(scope.head.path, "user/fork");
    }

    /// THE-718: the scope is memoised per worktree, so every input it reads must
    /// invalidate it. Walk one repo through each kind of change, asking between
    /// every step (the memo is hot on each repeat ask).
    #[test]
    fn memoised_scope_follows_branch_remote_and_config_changes() {
        let dir = fixture();
        let loc = GitLoc::Local(dir.path().to_path_buf());
        git(dir.path(), &["branch", "-M", "topic"]);
        // No origin: a stable, memoisable error.
        assert!(checkout_scope(&loc).is_err());
        assert!(checkout_scope(&loc).is_err());
        git(
            dir.path(),
            &["remote", "add", "origin", "https://github.com/org/base.git"],
        );
        let scope = checkout_scope(&loc).unwrap();
        assert_eq!(
            (scope.branch.as_str(), scope.head.path.as_str()),
            ("topic", "org/base")
        );
        assert_eq!(checkout_scope(&loc).unwrap(), scope, "hot repeat");
        // Push URL retargets the head identity.
        git(
            dir.path(),
            &[
                "remote",
                "set-url",
                "--push",
                "origin",
                "git@github.com:me/fork.git",
            ],
        );
        assert_eq!(checkout_scope(&loc).unwrap().head.path, "me/fork");
        // Origin URL retarget.
        git(
            dir.path(),
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/org/moved.git",
            ],
        );
        assert_eq!(checkout_scope(&loc).unwrap().origin.path, "org/moved");
        // Branch switch changes the branch (and its per-branch config).
        git(dir.path(), &["checkout", "-qb", "other"]);
        assert_eq!(checkout_scope(&loc).unwrap().branch, "other");
        git(dir.path(), &["config", "branch.other.remote", "extra"]);
        git(
            dir.path(),
            &["remote", "add", "extra", "https://github.com/org/extra.git"],
        );
        assert_eq!(checkout_scope(&loc).unwrap().base.path, "org/extra");
        // THE-3378: a tag named like the branch (which makes `--abbrev-ref`
        // print `heads/other`) must not change the branch or its config scope.
        git(dir.path(), &["tag", "other"]);
        let tagged = checkout_scope(&loc).unwrap();
        assert_eq!(
            (tagged.branch.as_str(), tagged.base.path.as_str()),
            ("other", "org/extra"),
            "same-named tag keeps branch.other.remote in force"
        );
        // Detached HEAD has no checkout scope.
        git(dir.path(), &["tag", "-d", "other"]);
        git(dir.path(), &["checkout", "-q", "--detach"]);
        assert!(checkout_scope(&loc).is_err());
        // The directory going away is an error, not the last good answer.
        let gone = GitLoc::Local(dir.path().join("nope"));
        assert!(checkout_scope(&gone).is_err());
    }
}
