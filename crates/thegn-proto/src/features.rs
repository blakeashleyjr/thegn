//! The registry of `Hello.features` strings.
//!
//! Every optional protocol feature a daemon can advertise is named here once;
//! daemon and client code refer to the constant, never to the string. A new
//! feature is a new constant plus an entry in [`ALL`]; a test fails on a
//! feature literal anywhere else in production code under `crates/`.

/// `Hello.features` entry advertising the view stream.
pub const FEATURE_VIEWS_V1: &str = "views.v1";
/// `Hello.features` entry advertising the typed sidebar stream.
pub const FEATURE_SIDEBAR_V1: &str = "sidebar.v1";
/// `Hello.features` entry advertising rich pull-request review views.
pub const FEATURE_REVIEW_V1: &str = "review.v1";
/// `Hello.features` entry advertising the personal notification inbox view.
pub const FEATURE_NOTIFICATIONS_V1: &str = "notifications.v1";
/// `Hello.features` entry advertising the monthly calendar view.
pub const FEATURE_CALENDAR_V1: &str = "calendar.v1";
/// `Hello.features` entry advertising the pipeline board view.
pub const FEATURE_PIPELINE_V1: &str = "pipeline.v1";
/// `Hello.features` entry advertising the open share/forward view.
pub const FEATURE_SHARES_V1: &str = "shares.v1";
/// `Hello.features` entry advertising the plugin counters and status-bar
/// segments view.
pub const FEATURE_PLUGINS_V1: &str = "plugins.v1";
/// `Hello.features` entry: the daemon acknowledges applied attach input.
pub const FEATURE_INPUT_ACK_V1: &str = "input-ack.v1";
/// `Hello.features` entry: observer attaches are read-only; their input
/// and resizes are refused and never reach the PTY.
pub const FEATURE_OBSERVER_READONLY: &str = "observer-readonly";
/// `Hello.features` entry: mutating HTTP requests honour an
/// `Idempotency-Key` header.
pub const FEATURE_IDEMPOTENCY_V1: &str = "idempotency.v1";
/// `Hello.features` entry: the attach upstream accepts a `paste`
/// message, bracketed and sanitised by the daemon.
pub const FEATURE_ATTACH_PASTE: &str = "attach-paste";
/// `Hello.features` entry: `resize=keep` on the attach query leaves the
/// shared PTY's size alone on a reconnect.
pub const FEATURE_ATTACH_KEEP_SIZE: &str = "attach-keep-size";
/// `Hello.features` entry: a token awaiting operator approval
/// gets the typed `pending_approval` error code.
pub const FEATURE_ERROR_PENDING_APPROVAL: &str = "error-pending-approval";
/// `Hello.features` entry: `OpenSpec.program = "tui"` is accepted.
pub const FEATURE_SESSION_PROGRAM_TUI: &str = "session-program-tui";
/// `Hello.features` entry: sessions carry the `parent_session` marker.
pub const FEATURE_SESSION_PARENT: &str = "session-parent";
/// `Hello.features` entry: the git stage and unstage operations.
pub const FEATURE_GIT_INDEX_V1: &str = "git-index.v1";
/// `Hello.features` entry: the git discard operation.
pub const FEATURE_GIT_DISCARD_V1: &str = "git-discard.v1";
/// `Hello.features` entry: the CI rerun and cancel operations.
pub const FEATURE_CI_CONTROL_V1: &str = "ci-control.v1";
/// `Hello.features` entry: the search routes.
pub const FEATURE_SEARCH_V1: &str = "search.v1";
/// `Hello.features` entry: the launch catalogue routes.
pub const FEATURE_LAUNCH_V1: &str = "launch.v1";

/// Every registered feature.
pub const ALL: &[&str] = &[
    FEATURE_VIEWS_V1,
    FEATURE_SIDEBAR_V1,
    FEATURE_REVIEW_V1,
    FEATURE_NOTIFICATIONS_V1,
    FEATURE_CALENDAR_V1,
    FEATURE_PIPELINE_V1,
    FEATURE_SHARES_V1,
    FEATURE_PLUGINS_V1,
    FEATURE_INPUT_ACK_V1,
    FEATURE_OBSERVER_READONLY,
    FEATURE_IDEMPOTENCY_V1,
    FEATURE_ATTACH_PASTE,
    FEATURE_ATTACH_KEEP_SIZE,
    FEATURE_ERROR_PENDING_APPROVAL,
    FEATURE_SESSION_PROGRAM_TUI,
    FEATURE_SESSION_PARENT,
    FEATURE_GIT_INDEX_V1,
    FEATURE_GIT_DISCARD_V1,
    FEATURE_CI_CONTROL_V1,
    FEATURE_SEARCH_V1,
    FEATURE_LAUNCH_V1,
];

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::ALL;

    fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display())) {
            let path = entry.expect("directory entry").path();
            if path.is_dir() {
                if path.file_name().is_some_and(|name| name != "tests") {
                    rust_files(&path, out);
                }
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }

    /// `(line number, feature)` for every feature literal in the production
    /// part of `source`: everything before its first `#[cfg(test)]` module.
    fn literals(source: &str) -> Vec<(usize, &'static str)> {
        let lines: Vec<&str> = source.lines().collect();
        let end = (0..lines.len())
            .find(|&at| {
                lines[at].trim() == "#[cfg(test)]"
                    && lines[at + 1..]
                        .iter()
                        .map(|line| line.trim())
                        .find(|line| !line.starts_with("#["))
                        .is_some_and(|line| line.starts_with("mod ") && line.ends_with('{'))
            })
            .unwrap_or(lines.len());
        lines[..end]
            .iter()
            .enumerate()
            .flat_map(|(at, line)| {
                ALL.iter()
                    .filter(move |feature| line.contains(&format!("\"{feature}\"")))
                    .map(move |feature| (at + 1, *feature))
            })
            .collect()
    }

    #[test]
    fn all_is_unique_and_complete() {
        let unique: BTreeSet<_> = ALL.iter().collect();
        assert_eq!(unique.len(), ALL.len());
        let declared = include_str!("features.rs")
            .lines()
            .filter(|line| line.starts_with("pub const FEATURE_"))
            .count();
        assert_eq!(
            declared,
            ALL.len(),
            "every FEATURE_ constant belongs in ALL"
        );
    }

    #[test]
    fn the_literal_scan_stops_at_the_test_module_only() {
        let source = "#[cfg(test)]\nuse x;\nlet a = \"views.v1\";\n#[cfg(test)]\nmod tests {\n\"search.v1\"\n}";
        assert_eq!(literals(source), [(3, "views.v1")]);
    }

    #[test]
    fn no_feature_literal_outside_registry() {
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut files = Vec::new();
        for entry in fs::read_dir(&crates).expect("read crates/") {
            let src = entry.expect("directory entry").path().join("src");
            if src.is_dir() {
                rust_files(&src, &mut files);
            }
        }
        assert!(
            files.len() > 100,
            "the scan found only {} files",
            files.len()
        );
        let mut found = Vec::new();
        for path in files {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if name == "tests.rs"
                || name.ends_with("_tests.rs")
                || path.ends_with("thegn-proto/src/features.rs")
            {
                continue;
            }
            let source = fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
            for (line, x) in literals(&source) {
                found.push(format!(
                    "feature string {x:?} is a literal at {}:{line}; use thegn_proto::features",
                    path.display()
                ));
            }
        }
        assert!(found.is_empty(), "{}", found.join("\n"));
    }
}
