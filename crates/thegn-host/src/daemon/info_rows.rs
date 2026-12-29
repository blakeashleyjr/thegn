//! `info.get`: the Info screen's report, built in the daemon.
//!
//! The report is the one `thegn info --json` prints and the TUI's Info popup
//! renders (`crate::cmd::info::gather_with_db`); this module only resolves the
//! target against the registry, hands the report builder the daemon's own live sessions,
//! and — for a caller that is not entitled to the whole report — applies
//! [`thegn_core::info_model::redact_for_remote`]. Everything blocking (the
//! database, git) runs on `spawn_blocking`.

use std::path::{Path, PathBuf};

use thegn_core::config::Config;
use thegn_core::db::Db;
use thegn_core::info_model::{self, InfoTarget, LiveFacts, SessionRow, Source};
use thegn_svc::control::{ControlApi, ControlError, ControlResult, InfoQuery, InfoReply};

use super::service::DaemonService;

/// `info.get` calls running at once in this process: each runs git over the
/// whole worktree, so a `read` token must not be able to fill the blocking pool.
pub(crate) const MAX_CONCURRENT_INFO: usize = 2;

static INFO_PERMITS: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(MAX_CONCURRENT_INFO);

/// The longest workspace or worktree selector accepted.
const MAX_SELECTOR_BYTES: usize = 4096;

/// Take an info slot or refuse (answered `429 rate_limited`). The permit is
/// moved into the blocking task, so the slot is held until the work really ends.
fn acquire() -> ControlResult<tokio::sync::SemaphorePermit<'static>> {
    INFO_PERMITS
        .try_acquire()
        .map_err(|_| ControlError::Unavailable(thegn_svc::control::INFO_BUSY_MESSAGE.into()))
}

impl DaemonService {
    /// Build a read-only broker dry-run and fetch the latest trace for the exact worktree.
    pub(crate) async fn native_placement_inspect(
        &self,
        query: thegn_svc::control::PlacementInspectQuery,
    ) -> ControlResult<thegn_svc::control::PlacementInspectReply> {
        if query.worktree.is_empty() || query.worktree.len() > MAX_SELECTOR_BYTES {
            return Err(ControlError::InvalidArgument(
                "placement.inspect needs a valid worktree path".into(),
            ));
        }
        let worktree = query.worktree;
        let config = self.config.clone();
        tokio::task::spawn_blocking(move || {
            use thegn_core::store::PlacementStore;
            let registry = Db::open().map_err(ControlError::Internal)?;
            let target = thegn_core::info_facts::resolve_target(
                &registry,
                None,
                Some(&worktree),
                Path::new("/"),
            )
            .map_err(|error| ControlError::NotFound(error.to_string()))?;
            if target.worktree.as_deref() != Some(worktree.as_str()) {
                return Err(ControlError::InvalidArgument(
                    "placement.inspect requires the exact registered worktree path".into(),
                ));
            }
            let plan = crate::placement_flow::plan(&config, &worktree)
                .map_err(ControlError::Internal)?
                .map(|value| thegn_svc::control::PlacementPlan {
                    decision: value.decision,
                    chosen: value.chosen,
                    candidates: value
                        .candidates
                        .into_iter()
                        .map(|candidate| thegn_svc::control::PlacementCandidate {
                            host: candidate.host,
                            outcome: candidate.outcome,
                        })
                        .collect(),
                });
            let db = Db::open().map_err(ControlError::Internal)?;
            let last_decision = db
                .placement_events(Some(&worktree), 1)
                .map_err(ControlError::Internal)?
                .into_iter()
                .next()
                .map(|event| {
                    let candidates = serde_json::from_str::<
                        Vec<thegn_svc::control::PlacementCandidate>,
                    >(&event.trace_json)
                    .unwrap_or_default();
                    thegn_svc::control::PlacementDecisionTrace {
                        ts: event.ts,
                        worktree: event.worktree,
                        decision: event.decision,
                        chosen: event.chosen,
                        candidates,
                    }
                });
            Ok(thegn_svc::control::PlacementInspectReply {
                worktree,
                plan,
                last_decision,
            })
        })
        .await
        .map_err(|e| ControlError::Internal(anyhow::anyhow!("placement.inspect task join: {e}")))?
    }

    /// `info.get`. `full` is the transport's decision from the authenticated
    /// caller; `false` returns the redacted subset and names what it withheld.
    pub(crate) async fn native_info_get(
        &self,
        query: InfoQuery,
        full: bool,
    ) -> ControlResult<InfoReply> {
        let InfoQuery {
            workspace,
            worktree,
        } = query;
        if workspace.is_none() && worktree.is_none() {
            return Err(ControlError::InvalidArgument(
                "info.get needs a workspace or a worktree".into(),
            ));
        }
        if [&workspace, &worktree]
            .into_iter()
            .flatten()
            .any(|selector| selector.len() > MAX_SELECTOR_BYTES)
        {
            return Err(ControlError::InvalidArgument(
                "info.get: a selector is too long".into(),
            ));
        }
        let permit = acquire()?;
        // The live sessions are the daemon's own table, read here (on the
        // async side) and handed to the blocking build: `thegn info` has to
        // ask a daemon for them, this one is the daemon.
        let sessions: Vec<SessionRow> = self
            .list_sessions()
            .await?
            .iter()
            .filter(|session| session.exited_at_ms.is_none())
            .map(crate::cmd::info::session_row)
            .collect();
        let config = self.config.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            build_reply(&config, workspace, worktree, sessions, full)
        })
        .await
        .map_err(|e| ControlError::Internal(anyhow::anyhow!("info.get: task join: {e}")))?
    }
}

/// Whether a failure from target resolution means "nothing registered matches"
/// (`not_found`) rather than "the request contradicts itself"
/// (`invalid_argument`). The resolver speaks in sentences; its two lookups both
/// open with "no ". Pure.
fn target_not_found(message: &str) -> bool {
    message.starts_with("no workspace ") || message.starts_with("no worktree ")
}

/// What a remote caller is told when the report could not be built: the cause
/// (a state-database path, a database or forge error) stays in the daemon log.
const REMOTE_BUILD_FAILED: &str = "info.get: the report could not be built";

/// Hide an internal failure's cause from a caller that is not entitled to the
/// whole report. Other classes (not found, bad selector) name only registry
/// paths and pass through.
fn scrub_for_remote(error: ControlError, full: bool) -> ControlError {
    match error {
        ControlError::Internal(cause) if !full => {
            tracing::warn!(target: "thegn::info", error = %format!("{cause:#}"), "info.get failed");
            ControlError::Internal(anyhow::anyhow!(REMOTE_BUILD_FAILED))
        }
        other => other,
    }
}

fn build_reply(
    config: &Config,
    workspace: Option<String>,
    worktree: Option<String>,
    sessions: Vec<SessionRow>,
    full: bool,
) -> ControlResult<InfoReply> {
    build_reply_inner(config, workspace, worktree, sessions, full)
        .map_err(|error| scrub_for_remote(error, full))
}

fn build_reply_inner(
    config: &Config,
    workspace: Option<String>,
    worktree: Option<String>,
    sessions: Vec<SessionRow>,
    full: bool,
) -> ControlResult<InfoReply> {
    let db = Db::open().map_err(ControlError::Internal)?;
    // `here` only matters when neither selector is given, which the caller has
    // already refused: a daemon has no working directory to default to.
    let target: InfoTarget = thegn_core::info_facts::resolve_target(
        &db,
        workspace.as_deref(),
        worktree.as_deref(),
        Path::new("/"),
    )
    .map_err(|error| {
        let message = format!("{error:#}");
        if target_not_found(&message) {
            ControlError::NotFound(message)
        } else {
            ControlError::InvalidArgument(message)
        }
    })?;
    let live = LiveFacts {
        read_git: true,
        git: None,
        git_source: None,
        activity: None,
        pipeline_stage: None,
        devcontainer: None,
        sessions: Some(sessions),
        sessions_source: Some(Source::Daemon),
        workspace_ahead: None,
    };
    let config_path: Option<PathBuf> =
        Some(crate::hydrate::config_source_path().unwrap_or_else(thegn_core::config::Config::path));
    let mut report = crate::cmd::info::gather_with_db(config, config_path, &target, live, &db)
        .map_err(ControlError::Internal)?;
    let redacted = if full {
        Vec::new()
    } else {
        info_model::redact_for_remote(&mut report)
    };
    let schema = report.schema;
    let report = serde_json::to_value(&report).map_err(|e| ControlError::Internal(e.into()))?;
    Ok(InfoReply {
        schema,
        report,
        redacted,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::store::WorkspaceStore;

    #[test]
    fn a_remote_caller_never_sees_the_cause_of_an_internal_failure() {
        let cause = || ControlError::Internal(anyhow::anyhow!("open /state/thegn.db: locked"));
        // `ControlError::Internal`'s Display is generic on main; the cause
        // travels in the inner error, so inspect that.
        let inner = |e: ControlError| match e {
            ControlError::Internal(cause) => format!("{cause:#}"),
            other => panic!("expected Internal, got {other:?}"),
        };
        let remote = inner(scrub_for_remote(cause(), false));
        assert!(remote.contains(REMOTE_BUILD_FAILED), "{remote}");
        assert!(!remote.contains("thegn.db"), "{remote}");
        // The entitled caller keeps the cause; other classes pass through.
        assert!(inner(scrub_for_remote(cause(), true)).contains("thegn.db"));
        assert!(matches!(
            scrub_for_remote(ControlError::NotFound("no worktree".into()), false),
            ControlError::NotFound(_)
        ));
    }

    #[test]
    fn info_slots_are_bounded_and_released_when_the_permit_drops() {
        let first = acquire().expect("a slot");
        let second = acquire().expect("a second slot");
        let busy = acquire().expect_err("the third is refused").to_string();
        assert!(
            busy.contains(thegn_svc::control::INFO_BUSY_MESSAGE),
            "{busy}"
        );
        drop(first);
        let again = acquire().expect("released on drop");
        drop((second, again));
    }

    #[test]
    fn only_the_two_lookups_that_found_nothing_are_not_found() {
        assert!(target_not_found(
            "no workspace with path, slug, or name app"
        ));
        assert!(target_not_found("no worktree with path or branch feat"));
        assert!(!target_not_found(
            "branch feat matches several worktrees: /a, /b"
        ));
        assert!(!target_not_found(
            "worktree /w does not belong to workspace /r"
        ));
    }

    #[test]
    fn a_registered_worktree_reports_in_full_and_a_remote_caller_gets_the_subset() {
        let _state = crate::daemon::support::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().display().to_string();
        let db = Db::open().unwrap();
        db.put_workspace(&root, "demo", "repo").unwrap();
        db.put_worktree("demo/feat", &root, &root, "feat", None, None)
            .unwrap();
        let sessions = vec![SessionRow {
            id: "s1".into(),
            program: "codex".into(),
            worktree: Some(root.clone()),
            attached: 1,
        }];

        let full = build_reply(
            &Config::default(),
            None,
            Some(root.clone()),
            sessions.clone(),
            true,
        )
        .unwrap();
        assert_eq!(full.schema, 1);
        assert!(full.redacted.is_empty());
        let has = |reply: &InfoReply, section: &str, key: &str| {
            reply.report[section]
                .as_array()
                .is_some_and(|fields| fields.iter().any(|f| f["key"] == key))
        };
        assert!(has(
            &full,
            "settings",
            info_model::keys::SANDBOX_SELECTED_BACKEND
        ));

        let remote = build_reply(&Config::default(), None, Some(root), sessions, false).unwrap();
        assert!(remote.redacted.contains(&"settings".to_string()));
        assert_eq!(remote.report["settings"], serde_json::json!([]));
        assert_eq!(remote.report["backends"], serde_json::json!([]));
        assert!(remote.report["sessions"].is_array(), "sessions are kept");
    }

    /// Regression: `info.get` resolved its target on one connection and then
    /// opened a second for the report while still holding the first, taking two
    /// of the gate's four slots per request.
    #[test]
    fn a_report_is_built_on_the_connection_that_resolved_its_target() {
        let _state = crate::daemon::support::IsolatedState::new();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().display().to_string();
        let db = Db::open().unwrap();
        db.put_workspace(&root, "demo", "repo").unwrap();
        db.put_worktree("demo/feat", &root, &root, "feat", None, None)
            .unwrap();
        drop(db);

        let before = thegn_core::db_open_stats::total_opens();
        build_reply(&Config::default(), None, Some(root), Vec::new(), true).unwrap();
        assert_eq!(
            thegn_core::db_open_stats::total_opens() - before,
            1,
            // This exact count relies on nextest running each test in its own process.
            "one info.get report must open the state database once"
        );
    }

    #[test]
    fn an_unregistered_target_is_not_found_and_no_selector_is_refused_upstream() {
        let _state = crate::daemon::support::IsolatedState::new();
        let error = build_reply(
            &Config::default(),
            None,
            Some("/not/registered".into()),
            Vec::new(),
            true,
        )
        .unwrap_err();
        assert!(matches!(error, ControlError::NotFound(_)), "{error:?}");
    }
}
