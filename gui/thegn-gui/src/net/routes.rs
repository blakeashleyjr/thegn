//! The daemon HTTP routes the GUI calls through `call_json`, in one place.
//!
//! Every `/v1/…` literal of the client lives here (a ratchet keeps it so):
//! the drivers name a route by constant or builder, never by an ad-hoc string,
//! so a route that moves is one edit and a typo cannot hide in a request body
//! helper. Routes with a typed `thegn-client` method do not appear: they have
//! no literal to keep.

/// `POST /v1/sessions`: open a session.
pub const SESSIONS: &str = "/v1/sessions";
/// `GET /v1/launch/catalog`.
pub const LAUNCH_CATALOG: &str = "/v1/launch/catalog";
/// `POST /v1/launch/open`.
pub const LAUNCH_OPEN: &str = "/v1/launch/open";
/// `POST /v1/search/query`.
pub const SEARCH_QUERY: &str = "/v1/search/query";
/// `POST /v1/search/replace`.
pub const SEARCH_REPLACE: &str = "/v1/search/replace";
/// `POST /v1/notify/read`.
pub const NOTIFY_READ: &str = "/v1/notify/read";
/// `POST /v1/notify/read-all`.
pub const NOTIFY_READ_ALL: &str = "/v1/notify/read-all";
/// `POST /v1/actions/invoke`.
pub const ACTIONS_INVOKE: &str = "/v1/actions/invoke";
/// `POST /v1/bindings`.
pub const BINDINGS_SET: &str = "/v1/bindings";
/// `POST /v1/connections/act`.
pub const CONNECTIONS_ACT: &str = "/v1/connections/act";
/// `GET /v1/git/diff` (the query is built by [`git_diff`]).
pub const GIT_DIFF: &str = "/v1/git/diff";
/// `POST /v1/git/stage-lines`.
pub const GIT_STAGE_LINES: &str = "/v1/git/stage-lines";
/// `POST /v1/git/unstage`.
pub const GIT_UNSTAGE: &str = "/v1/git/unstage";
/// `POST /v1/git/discard`.
pub const GIT_DISCARD: &str = "/v1/git/discard";
/// `POST /v1/git/stage`.
pub const GIT_STAGE: &str = "/v1/git/stage";
/// `POST /v1/git/commit`.
pub const GIT_COMMIT: &str = "/v1/git/commit";
/// `POST /v1/git/sync`.
pub const GIT_SYNC: &str = "/v1/git/sync";
/// `POST /v1/ci/rerun`.
pub const CI_RERUN: &str = "/v1/ci/rerun";
/// `POST /v1/ci/cancel`.
pub const CI_CANCEL: &str = "/v1/ci/cancel";
/// `POST /v1/ci/trigger`.
pub const CI_TRIGGER: &str = "/v1/ci/trigger";
/// `GET /v1/pr/status`.
pub const PR_STATUS: &str = "/v1/pr/status";
/// `GET /v1/issues`.
pub const ISSUES: &str = "/v1/issues";

/// Percent-escape `value` for a query component. `/` is kept (paths).
pub fn escape(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `GET /v1/worktrees/sandbox-profile?worktree=…`: the pinned isolation
/// profile (read scope).
pub fn sandbox_profile(worktree: &str) -> String {
    format!(
        "/v1/worktrees/sandbox-profile?worktree={}",
        escape(worktree)
    )
}

/// `GET /v1/info?worktree=…`: the Info report (read scope; the daemon redacts
/// it for a caller that is not an admin).
pub fn info(worktree: &str) -> String {
    format!("/v1/info?worktree={}", escape(worktree))
}

/// `POST /v1/placement/inspect`: read the exact worktree's plan and trace.
pub fn placement_inspect() -> String {
    "/v1/placement/inspect".into()
}

/// `DELETE /v1/sessions/{id}`: kill one session.
pub fn session(id: &str) -> String {
    format!("/v1/sessions/{}", escape(id).replace('/', "%2F"))
}

/// `GET /v1/bindings?worktree=…`.
pub fn bindings_list(worktree: &str) -> String {
    format!("/v1/bindings?worktree={}", escape(worktree))
}

/// `GET /v1/git/diff`: the file list of `worktree`, or one file's hunks when
/// `path` is given, against `against` (`index`, `head`, `base`) when given.
pub fn git_diff(
    worktree: &str,
    path: Option<&str>,
    against: Option<&str>,
    offset: usize,
) -> String {
    let mut url = format!("{GIT_DIFF}?worktree={}", escape(worktree));
    if let Some(path) = path {
        url.push_str(&format!("&path={}", escape(path)));
    }
    if let Some(against) = against {
        url.push_str(&format!("&against={against}"));
    }
    url.push_str(&format!("&offset={offset}"));
    url
}

/// `GET /v1/ci/runs?worktree=…&limit=100`.
pub fn ci_runs(worktree: &str) -> String {
    format!("/v1/ci/runs?worktree={}&limit=100", escape(worktree))
}

/// `GET /v1/merge/list?worktree=…`.
pub fn merge_list(worktree: &str) -> String {
    format!("/v1/merge/list?worktree={}", escape(worktree))
}

/// `GET /v1/pr_queue?repo=…`.
pub fn pr_queue(repo: &str) -> String {
    format!("/v1/pr_queue?repo={}", escape(repo))
}

/// `GET /v1/ci/logs` for one job's last 2000 lines.
pub fn ci_logs(worktree: &str, run: &str, job: &str) -> String {
    format!(
        "/v1/ci/logs?worktree={}&run={}&job={}&tail_lines=2000",
        escape(worktree),
        escape(run),
        escape(job)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_values_are_escaped_and_paths_keep_their_slashes() {
        assert_eq!(escape("a b&c=d/é"), "a%20b%26c%3Dd/%C3%A9");
    }

    #[test]
    fn the_diff_route_builds_every_shape_the_drivers_ask_for() {
        assert_eq!(
            git_diff("/w", None, None, 0),
            "/v1/git/diff?worktree=/w&offset=0"
        );
        assert_eq!(
            git_diff("/w", None, Some("head"), 5),
            "/v1/git/diff?worktree=/w&against=head&offset=5"
        );
        assert_eq!(
            git_diff("/w", Some("a b.rs"), None, 2),
            "/v1/git/diff?worktree=/w&path=a%20b.rs&offset=2"
        );
        assert_eq!(
            git_diff("/w", Some("a.rs"), Some("base"), 9),
            "/v1/git/diff?worktree=/w&path=a.rs&against=base&offset=9"
        );
    }

    #[test]
    fn a_session_id_is_one_path_segment() {
        assert_eq!(session("top-a1b2"), "/v1/sessions/top-a1b2");
        assert_eq!(session("a/b c"), "/v1/sessions/a%2Fb%20c");
    }

    #[test]
    fn the_read_routes_escape_their_arguments() {
        assert_eq!(bindings_list("/a b"), "/v1/bindings?worktree=/a%20b");
        assert_eq!(ci_runs("/w"), "/v1/ci/runs?worktree=/w&limit=100");
        assert_eq!(merge_list("/w"), "/v1/merge/list?worktree=/w");
        assert_eq!(pr_queue("/r"), "/v1/pr_queue?repo=/r");
        assert_eq!(info("/r/a b"), "/v1/info?worktree=/r/a%20b");
        assert_eq!(
            ci_logs("/w", "1&2", "j"),
            "/v1/ci/logs?worktree=/w&run=1%262&job=j&tail_lines=2000"
        );
    }
}
