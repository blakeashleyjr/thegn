//! What the daemon's `search.query` / `search.replace` routes accept, and what
//! to tell the user when they refuse.
//!
//! The limits mirror the daemon's (`daemon/search_rows.rs`), so a request that
//! would be refused for its shape is stopped at the keyboard, in the field that
//! caused it, instead of after a round trip. The daemon stays the authority:
//! every limit is checked there too, and a refusal that gets past this module
//! is explained by [`explain`].

use crate::net::MutationError;

/// Longest query, bytes.
pub const MAX_QUERY_BYTES: usize = 4096;
/// Longest replacement, bytes.
pub const MAX_REPLACEMENT_BYTES: usize = 8 * 1024;
/// Most globs in one list.
pub const MAX_GLOBS: usize = 16;
/// Longest glob, bytes.
pub const MAX_GLOB_BYTES: usize = 256;
/// Most wildcard groups (runs of `*`) in one glob.
pub const MAX_GLOB_STARS: usize = 3;

/// The fields a [`Problem`] can be in: the index the search overlay keeps as
/// its focused field.
pub const QUERY: usize = 0;
/// The replacement field.
pub const REPLACEMENT: usize = 1;
/// The include-glob field.
pub const INCLUDE: usize = 2;
/// The exclude-glob field.
pub const EXCLUDE: usize = 3;

/// The globs a field holds: separated by commas or white space.
pub fn parse_globs(text: &str) -> Vec<String> {
    text.split(|c: char| c == ',' || c.is_whitespace())
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

/// One field the daemon would refuse, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    /// Which field ([`QUERY`], [`REPLACEMENT`], [`INCLUDE`], [`EXCLUDE`]).
    pub field: usize,
    /// What to say next to it.
    pub text: String,
}

fn problem(field: usize, text: impl Into<String>) -> Option<Problem> {
    Some(Problem {
        field,
        text: text.into(),
    })
}

fn glob_problem(field: usize, kind: &str, globs: &[String]) -> Option<Problem> {
    if globs.len() > MAX_GLOBS {
        return problem(
            field,
            format!(
                "{} {kind} globs; at most {MAX_GLOBS} are allowed",
                globs.len()
            ),
        );
    }
    for glob in globs {
        if glob.len() > MAX_GLOB_BYTES || glob.contains('\0') {
            return problem(
                field,
                format!("`{glob}` is not a valid {kind} glob (at most {MAX_GLOB_BYTES} bytes)"),
            );
        }
        if glob.starts_with('/') || glob.starts_with('\\') || glob.as_bytes().get(1) == Some(&b':')
        {
            return problem(
                field,
                format!("{kind} glob `{glob}` must be relative to the worktree"),
            );
        }
        if glob.split(['/', '\\']).any(|segment| segment == "..") {
            return problem(field, format!("{kind} glob `{glob}` may not contain `..`"));
        }
        let groups = glob
            .split(|c| c != '*')
            .filter(|run| !run.is_empty())
            .count();
        if groups > MAX_GLOB_STARS {
            return problem(
                field,
                format!(
                    "{kind} glob `{glob}` has {groups} wildcard groups; at most {MAX_GLOB_STARS}"
                ),
            );
        }
    }
    None
}

/// The first thing wrong with a request's shape, if anything. An empty query
/// is not a problem here (the overlay says "Enter a search query first").
pub fn check(
    query: &str,
    replacement: Option<&str>,
    include: &str,
    exclude: &str,
) -> Option<Problem> {
    if query.len() > MAX_QUERY_BYTES || query.contains('\0') {
        return problem(
            QUERY,
            format!("Query is {} bytes; at most {MAX_QUERY_BYTES}", query.len()),
        );
    }
    if let Some(replacement) = replacement
        && (replacement.len() > MAX_REPLACEMENT_BYTES || replacement.contains('\0'))
    {
        return problem(
            REPLACEMENT,
            format!(
                "Replacement is {} bytes; at most {MAX_REPLACEMENT_BYTES}",
                replacement.len()
            ),
        );
    }
    glob_problem(INCLUDE, "include", &parse_globs(include))
        .or_else(|| glob_problem(EXCLUDE, "exclude", &parse_globs(exclude)))
}

/// Which request a failure answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// `search.query`.
    Query,
    /// `search.replace` without a plan id: the preview.
    Preview,
    /// `search.replace` with the previewed plan id.
    Apply,
}

/// What a failure means for the overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The previewed plan no longer matches the files: nothing was written, and
    /// the preview must be asked for again.
    Stale,
    /// The daemon is at its limit of concurrent searches or mutations; the same
    /// request may be repeated shortly.
    Busy,
    /// The request is outside the daemon's bounds: narrow it.
    TooBig,
    /// The request's shape was refused.
    Refused,
    /// The token lacks the scope the route needs.
    Scope,
    /// The worktree is not one the daemon knows.
    Unknown,
    /// The connection is not allowed this topic, or the daemon lacks the route.
    Unavailable,
    /// Anything else, with the daemon's words.
    Other,
}

/// A failure, in words, and what kind it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Explained {
    /// What to show.
    pub text: String,
    /// What it means.
    pub kind: Kind,
}

fn route(op: Op) -> &'static str {
    match op {
        Op::Query => "search.query",
        Op::Preview | Op::Apply => "search.replace",
    }
}

/// Words for one failed request. Matches on the daemon's code, never on its
/// wording; the daemon's message is appended where it carries the detail
/// (which limit, which file).
pub fn explain(op: Op, error: &MutationError) -> Explained {
    let detail = error.message.trim();
    let with = |head: &str| {
        if detail.is_empty() {
            head.to_string()
        } else {
            format!("{head}: {detail}")
        }
    };
    let (kind, text) = match error.code.as_deref() {
        Some("failed_precondition" | "conflict") if op == Op::Apply => (
            Kind::Stale,
            "The files changed since the preview, so nothing was written. Preview again (Enter) to replace against the current files.".to_string(),
        ),
        Some("failed_precondition" | "conflict") => (
            Kind::Refused,
            with("The daemon refused the replacement"),
        ),
        // The reply to an apply was lost: files may have been written. The
        // overlay previews again (a read) and says so; it never applies again.
        Some("outcome_unknown") if op == Op::Apply => (
            Kind::Other,
            format!(
                "The replacement may have been applied ({}). The preview is being rebuilt from the current files.",
                crate::net::fault::OUTCOME_UNKNOWN_TEXT
            ),
        ),
        Some("in_progress") => (
            Kind::Busy,
            "A replacement is already running in this worktree. Try again when it finishes.".to_string(),
        ),
        // Permit exhaustion (HTTP 429, `rate_limited`) used to answer
        // `unavailable`; both mean "come back shortly".
        Some("unavailable" | "rate_limited") => (
            Kind::Busy,
            if detail.contains("git mutation") {
                "Another git operation is running in this worktree. Try again when it finishes.".to_string()
            } else if op == Op::Apply {
                with("The replacement was interrupted or the daemon is busy; nothing may have been written, so preview again")
            } else {
                "Another search is running on the daemon. Try again in a moment.".to_string()
            },
        ),
        Some("resource_exhausted") => (
            Kind::TooBig,
            with(match op {
                Op::Query => "The search is too large for the daemon",
                _ => "The replacement is too large to preview; narrow the query or the globs",
            }),
        ),
        Some("bad_request" | "invalid_argument") => (Kind::Refused, with("The daemon refused the request")),
        Some("not_found" | "gone") => (
            Kind::Unknown,
            with("The daemon does not know this worktree (it must be registered and local)"),
        ),
        Some("no_scope") => (
            Kind::Scope,
            format!(
                "{} needs the {} scope, which this connection was not paired with ({}). Pair again with a token that grants it.",
                route(op),
                if op == Op::Query { "read" } else { "git" },
                if detail.is_empty() { "no_scope" } else { detail },
            ),
        ),
        Some("forbidden_topic") => (
            Kind::Unavailable,
            format!(
                "The daemon did not allow {} on this connection; pair with --allow-topic {}.",
                route(op),
                route(op)
            ),
        ),
        _ if error.is_unimplemented() => (
            Kind::Unavailable,
            "Search is not available on this daemon.".to_string(),
        ),
        _ => (Kind::Other, if detail.is_empty() { "The request failed".into() } else { detail.to_string() }),
    };
    Explained { text, kind }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(code: &str, message: &str) -> MutationError {
        MutationError {
            code: Some(code.into()),
            message: message.into(),
        }
    }

    #[test]
    fn globs_split_on_commas_and_white_space() {
        assert_eq!(
            parse_globs("*.rs, src/**\ttests/*.md"),
            ["*.rs", "src/**", "tests/*.md"]
        );
        assert!(parse_globs(" , ").is_empty());
    }

    #[test]
    fn a_well_formed_request_has_no_problem() {
        assert_eq!(
            check("needle", Some("pin"), "src/**/*.rs", "target/**"),
            None
        );
        assert_eq!(
            check("", None, "", ""),
            None,
            "an empty query is the overlay's own message"
        );
    }

    #[test]
    fn the_daemon_limits_are_stopped_in_the_field_that_breaks_them() {
        let q = check(&"x".repeat(MAX_QUERY_BYTES + 1), None, "", "").unwrap();
        assert_eq!(q.field, QUERY);
        assert!(q.text.contains("4096"), "{}", q.text);
        assert_eq!(
            check("a", Some(&"r".repeat(MAX_REPLACEMENT_BYTES + 1)), "", "")
                .unwrap()
                .field,
            REPLACEMENT
        );
        assert_eq!(check("a\0b", None, "", "").unwrap().field, QUERY);
        let many = vec!["a"; MAX_GLOBS + 1].join(",");
        let p = check("a", None, &many, "").unwrap();
        assert_eq!((p.field, p.text.contains("at most 16")), (INCLUDE, true));
        assert_eq!(check("a", None, "", &many).unwrap().field, EXCLUDE);
        assert_eq!(
            check("a", None, &"g".repeat(MAX_GLOB_BYTES + 1), "")
                .unwrap()
                .field,
            INCLUDE
        );
        // The boundary values pass.
        assert_eq!(
            check(
                &"x".repeat(MAX_QUERY_BYTES),
                None,
                &"g".repeat(MAX_GLOB_BYTES),
                ""
            )
            .map(|p| p.field),
            None
        );
    }

    #[test]
    fn globs_must_stay_inside_the_worktree_and_not_explode() {
        for absolute in ["/etc/*", "\\share", "C:/x"] {
            let p = check("a", None, absolute, "").unwrap();
            assert!(p.text.contains("relative"), "{absolute}: {}", p.text);
        }
        assert!(
            check("a", None, "src/../*", "")
                .unwrap()
                .text
                .contains("..")
        );
        assert!(
            check("a", None, "", "*a*a*a*b")
                .unwrap()
                .text
                .contains("wildcard")
        );
        assert_eq!(
            check("a", None, "**/*.rs", ""),
            None,
            "one run of stars per group is one group"
        );
        assert_eq!(check("a", None, "*a*a*b", ""), None, "three groups pass");
    }

    #[test]
    fn a_stale_plan_on_apply_says_nothing_was_written_and_to_preview_again() {
        let e = explain(
            Op::Apply,
            &err("failed_precondition", "plan does not match"),
        );
        assert_eq!(e.kind, Kind::Stale);
        assert!(
            e.text.contains("nothing was written") && e.text.contains("Preview again"),
            "{}",
            e.text
        );
        // The same code on a preview is a refusal with the daemon's reason.
        let p = explain(
            Op::Preview,
            &err("failed_precondition", "a.rs is a symlink"),
        );
        assert_eq!(p.kind, Kind::Refused);
        assert!(p.text.contains("a.rs is a symlink"));
    }

    #[test]
    fn busy_too_big_refused_scope_and_unknown_are_each_their_own_words() {
        let busy = explain(Op::Query, &err("unavailable", "2 searches running"));
        assert_eq!(busy.kind, Kind::Busy);
        assert!(
            busy.text.contains("Another search is running"),
            "{}",
            busy.text
        );
        let limited = explain(Op::Query, &err("rate_limited", "search permits exhausted"));
        assert_eq!(
            (limited.kind, &limited.text),
            (Kind::Busy, &busy.text),
            "429 reads as the old unavailable"
        );
        assert_eq!(
            explain(Op::Preview, &err("resource_exhausted", "plan exceeds")).kind,
            Kind::TooBig,
            "413 stays too-large"
        );
        let lost = explain(Op::Apply, &err("outcome_unknown", ""));
        assert!(
            lost.text.contains("may have been applied") && lost.text.contains("outcome unknown"),
            "{}",
            lost.text
        );
        assert_eq!(explain(Op::Apply, &err("in_progress", "")).kind, Kind::Busy);
        assert_eq!(explain(Op::Preview, &err("gone", "")).kind, Kind::Unknown);
        let git = explain(
            Op::Apply,
            &err("unavailable", "another git mutation is running"),
        );
        assert!(git.text.contains("git operation"), "{}", git.text);
        let big = explain(
            Op::Preview,
            &err("resource_exhausted", "plan exceeds 1000 matches"),
        );
        assert_eq!(big.kind, Kind::TooBig);
        assert!(
            big.text.contains("plan exceeds 1000 matches") && big.text.contains("narrow"),
            "{}",
            big.text
        );
        for code in ["bad_request", "invalid_argument"] {
            let bad = explain(Op::Query, &err(code, "bad regex: unclosed group"));
            assert_eq!(bad.kind, Kind::Refused);
            assert!(bad.text.contains("unclosed group"), "{}", bad.text);
        }
        let scope = explain(Op::Preview, &err("no_scope", "missing required scope: git"));
        assert_eq!(scope.kind, Kind::Scope);
        assert!(
            scope.text.contains("git scope") && scope.text.contains("search.replace"),
            "{}",
            scope.text
        );
        assert!(
            explain(Op::Query, &err("no_scope", "x"))
                .text
                .contains("read scope")
        );
        let unknown = explain(Op::Preview, &err("not_found", "no such worktree"));
        assert_eq!(unknown.kind, Kind::Unknown);
        let topic = explain(Op::Query, &err("forbidden_topic", ""));
        assert!(
            topic.text.contains("--allow-topic search.query"),
            "{}",
            topic.text
        );
        assert_eq!(
            explain(Op::Query, &err("unimplemented", "")).kind,
            Kind::Unavailable
        );
        assert_eq!(
            explain(Op::Query, &MutationError::from("connection reset")).text,
            "connection reset"
        );
    }
}
