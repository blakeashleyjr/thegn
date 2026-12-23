//! `thegn env sync-retry [--json]`: retry retained provider sync pull-backs.
//!
//! This command only pulls data back into an existing worktree. It never
//! destroys or tears down the provider sandbox; that remains an explicit
//! `env down` operation after the user has checked the result.

use std::path::Path;

use anyhow::Result;
use thegn_core::outln;
use thegn_svc::sync_journal::{SyncJournalEntry, SyncState};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetryOutcome {
    Pulled,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RetryRow {
    pub worktree: String,
    pub env: String,
    pub sandbox: String,
    pub outcome: RetryOutcome,
    pub detail: Option<String>,
}

/// The rows retried plus the journal files that could not be read (and so
/// could not be retried).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetryReport {
    pub rows: Vec<RetryRow>,
    pub unreadable: Vec<String>,
}

const WORKTREE_GONE: &str = "worktree directory is gone; the entry is kept (thegn doctor lists it)";
const PULL_IN_PROGRESS: &str = "a pull may be running in another thegn process";
const PULL_ON_CLOSE: &str = "pull-back runs when the worktree closes";

pub fn run(json: bool) -> Result<()> {
    let RetryReport { rows, unreadable } = retry_failed()?;

    if json {
        super::emit_json(&serde_json::json!({ "rows": rows, "unreadable": unreadable }))?;
    } else if !rows.is_empty() {
        let table_rows = rows
            .iter()
            .map(|row| {
                vec![
                    display_text(&row.worktree),
                    display_text(&row.env),
                    display_text(&row.sandbox),
                    outcome_name(row.outcome).to_owned(),
                    row.detail.as_deref().map(display_text).unwrap_or_default(),
                ]
            })
            .collect::<Vec<_>>();
        outln!("{}", super::fleet::table(&table_rows));
        for row in rows
            .iter()
            .filter(|row| row.outcome == RetryOutcome::Pulled)
        {
            outln!("{}", teardown_hint(row));
        }
    }
    if !json {
        for line in unreadable_lines(&unreadable) {
            outln!("{line}");
        }
    }

    let failed = rows
        .iter()
        .filter(|row| row.outcome == RetryOutcome::Failed)
        .count();
    let mut problems = Vec::new();
    if failed > 0 {
        problems.push(format!("{failed} pull-back(s) still failing"));
    }
    if !unreadable.is_empty() {
        problems.push(format!("{} journal entr(ies) unreadable", unreadable.len()));
    }
    if !problems.is_empty() {
        anyhow::bail!("{}", problems.join("; "));
    }
    Ok(())
}

/// One line per unreadable journal file, naming its basename.
fn unreadable_lines(unreadable: &[String]) -> Vec<String> {
    let dir = thegn_svc::sync_journal::dir();
    unreadable
        .iter()
        .map(|name| unreadable_line(&dir.join(name)))
        .collect()
}

fn unreadable_line(path: &Path) -> String {
    let basename = path
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("<non-UTF-8 filename>");
    format!(
        "journal entry {} is unreadable and was not retried; inspect or remove it",
        escape_filename(basename)
    )
}

fn escape_filename(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if thegn_core::terminal_text::is_terminal_sensitive(character) {
                character.escape_default().to_string()
            } else {
                character.to_string()
            }
        })
        .collect()
}

/// Retry every failed pull-back once (the `env sync-retry` core). Never destroys a sandbox.
pub(crate) fn retry_failed() -> Result<RetryReport> {
    let dir = thegn_svc::sync_journal::dir();
    retry_failed_at(&dir, &|path| Path::new(path).is_dir(), &mut |path| {
        match thegn_svc::sync_journal::load_at(&dir, path) {
            Ok(Some(entry)) if matches!(entry.state, SyncState::Failed { .. }) => {
                crate::agent::deprovision_sync(path)
            }
            Ok(Some(_)) => Err(
                "the journal entry changed since it was listed (no longer failed); not pulled"
                    .to_owned(),
            ),
            Ok(None) => {
                Err("the journal entry was removed since it was listed; not pulled".to_owned())
            }
            Err(error) => Err(format!("journal entry unreadable: {error:#}")),
        }
    })
}

fn retry_failed_at(
    directory: &Path,
    worktree_exists: &dyn Fn(&str) -> bool,
    pull: &mut dyn FnMut(&str) -> Result<(), String>,
) -> Result<RetryReport> {
    let view = thegn_svc::sync_journal::list_at(directory)?;
    let rows = retry_with(view.entries, worktree_exists, pull);
    Ok(RetryReport {
        rows,
        unreadable: view.unreadable,
    })
}

/// One toast line: "pull-backs: N pulled, M still failing, K skipped" or "no failed pull-backs",
/// followed by "; U journal entries unreadable" when any journal file could not be read.
pub(crate) fn summary_line(report: &RetryReport) -> String {
    let base = rows_summary(&report.rows);
    match report.unreadable.len() {
        0 => base,
        bad => format!("{base}; {bad} journal entries unreadable"),
    }
}

fn rows_summary(rows: &[RetryRow]) -> String {
    if rows.is_empty() {
        return "no failed pull-backs".to_owned();
    }

    let pulled = rows
        .iter()
        .filter(|row| row.outcome == RetryOutcome::Pulled)
        .count();
    let failed = rows
        .iter()
        .filter(|row| row.outcome == RetryOutcome::Failed)
        .count();
    let skipped = rows
        .iter()
        .filter(|row| row.outcome == RetryOutcome::Skipped)
        .count();
    format!("pull-backs: {pulled} pulled, {failed} still failing, {skipped} skipped")
}

/// The palette action: runs [`retry_failed`] off the loop, then posts one toast and wakes the loop.
pub(crate) fn spawn_retry(
    toast_tx: tokio::sync::mpsc::UnboundedSender<crate::hydrate::RefreshKind>,
    waker: termwiz::terminal::TerminalWaker,
) {
    tokio::task::spawn_blocking(move || {
        let (message, priority) = match retry_failed() {
            Ok(report) => {
                let priority = if !report.unreadable.is_empty()
                    || report
                        .rows
                        .iter()
                        .any(|row| row.outcome == RetryOutcome::Failed)
                {
                    thegn_core::notification::Priority::Alert
                } else {
                    thegn_core::notification::Priority::Info
                };
                (summary_line(&report), priority)
            }
            Err(error) => {
                let first_line = format!("{error:#}")
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .take(160)
                    .collect::<String>();
                (
                    format!("pull-back retry failed: {first_line}"),
                    thegn_core::notification::Priority::Alert,
                )
            }
        };
        if let Err(error) = toast_tx.send(crate::hydrate::RefreshKind::Toast { message, priority })
        {
            tracing::debug!(target: "thegn::env", %error, "pull-back retry toast receiver is gone");
        }
        if let Err(error) = waker.wake() {
            tracing::debug!(target: "thegn::env", %error, "pull-back retry toast wake failed");
        }
    });
}

pub(crate) fn retry_with(
    entries: Vec<SyncJournalEntry>,
    worktree_exists: &dyn Fn(&str) -> bool,
    pull: &mut dyn FnMut(&str) -> Result<(), String>,
) -> Vec<RetryRow> {
    entries
        .into_iter()
        .map(|entry| {
            // Keep journal identifiers intact in JSON; human rendering applies
            // terminal-safe display rules without changing the returned row.
            let worktree = entry.worktree;
            let env = entry.env_name;
            let sandbox = entry.sandbox;
            let (outcome, detail) = match entry.state {
                SyncState::Failed { reason: _ } if !worktree_exists(&worktree) => {
                    (RetryOutcome::Skipped, Some(WORKTREE_GONE.to_owned()))
                }
                SyncState::Failed { reason: _ } => match pull(&worktree) {
                    Ok(()) => (RetryOutcome::Pulled, None),
                    Err(error) => (RetryOutcome::Failed, Some(sanitize(&error))),
                },
                SyncState::Uploaded => (RetryOutcome::Skipped, Some(PULL_ON_CLOSE.to_owned())),
                SyncState::Pulling => (RetryOutcome::Skipped, Some(PULL_IN_PROGRESS.to_owned())),
            };
            RetryRow {
                worktree,
                env,
                sandbox,
                outcome,
                detail,
            }
        })
        .collect()
}

fn outcome_name(outcome: RetryOutcome) -> &'static str {
    match outcome {
        RetryOutcome::Pulled => "pulled",
        RetryOutcome::Failed => "failed",
        RetryOutcome::Skipped => "skipped",
    }
}

/// A bounded, control-free detail line (error text).
fn sanitize(value: &str) -> String {
    value
        .chars()
        .take(300)
        .map(|character| {
            if thegn_core::terminal_text::is_terminal_sensitive(character) {
                '\u{fffd}'
            } else {
                character
            }
        })
        .collect()
}

fn display_text(value: &str) -> String {
    thegn_core::terminal_text::display_text(value).into_owned()
}

fn teardown_hint(row: &RetryRow) -> String {
    let sandbox = display_text(&row.sandbox);
    if row
        .worktree
        .chars()
        .any(thegn_core::terminal_text::is_terminal_sensitive)
    {
        format!(
            concat!(
                "sandbox {sandbox} is kept; its worktree path contains terminal-sensitive ",
                "characters; use the exact worktree path from `thegn env sync-retry --json` ",
                "with `thegn env down`"
            ),
            sandbox = sandbox
        )
    } else {
        format!(
            "sandbox {sandbox} is kept; thegn env down --worktree {} removes it",
            shell_quote(&row.worktree)
        )
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;
    use std::collections::BTreeMap;

    fn entry(worktree: &str, state: SyncState) -> SyncJournalEntry {
        SyncJournalEntry {
            version: thegn_svc::sync_journal::JOURNAL_VERSION,
            worktree: worktree.into(),
            env_name: "remote".into(),
            provider: "sprites".into(),
            sandbox: "sprite-1".into(),
            workdir: "/workspace".into(),
            baseline: BTreeMap::new(),
            state,
            uploaded_at_ms: 0,
            updated_at_ms: 0,
        }
    }

    #[test]
    fn failed_entry_with_worktree_is_pulled() {
        let mut pulled = Vec::new();
        let rows = retry_with(
            vec![entry(
                "/worktree/a",
                SyncState::Failed {
                    reason: "previous failure".into(),
                },
            )],
            &|path| path == "/worktree/a",
            &mut |path| {
                pulled.push(path.to_owned());
                Ok(())
            },
        );

        assert_eq!(pulled, ["/worktree/a"]);
        assert_eq!(rows[0].outcome, RetryOutcome::Pulled);
        assert_eq!(rows[0].detail, None);
    }

    #[test]
    fn failed_entry_without_worktree_is_skipped_and_kept() {
        let mut called = false;
        let rows = retry_with(
            vec![entry(
                "/worktree/gone",
                SyncState::Failed {
                    reason: "previous failure".into(),
                },
            )],
            &|_| false,
            &mut |_| {
                called = true;
                Ok(())
            },
        );

        assert!(!called);
        assert_eq!(rows[0].outcome, RetryOutcome::Skipped);
        assert_eq!(rows[0].detail.as_deref(), Some(WORKTREE_GONE));
    }

    #[test]
    fn uploaded_and_pulling_are_skipped() {
        let rows = retry_with(
            vec![
                entry("/worktree/uploaded", SyncState::Uploaded),
                entry("/worktree/pulling", SyncState::Pulling),
            ],
            &|_| panic!("non-failed entries must not inspect the worktree"),
            &mut |_| panic!("non-failed entries must not pull"),
        );

        assert_eq!(rows[0].outcome, RetryOutcome::Skipped);
        assert_eq!(rows[0].detail.as_deref(), Some(PULL_ON_CLOSE));
        assert_eq!(rows[1].outcome, RetryOutcome::Skipped);
        assert_eq!(rows[1].detail.as_deref(), Some(PULL_IN_PROGRESS));
    }

    #[test]
    fn pull_error_is_failed_and_sanitized() {
        let rows = retry_with(
            vec![entry(
                "/worktree/a",
                SyncState::Failed {
                    reason: "old failure".into(),
                },
            )],
            &|_| true,
            &mut |_| Err("bad\n\u{1b}[31mnetwork\u{7}".into()),
        );

        let detail = rows[0].detail.as_deref().expect("pull error detail");
        assert_eq!(rows[0].outcome, RetryOutcome::Failed);
        assert!(
            !detail
                .chars()
                .any(thegn_core::terminal_text::is_terminal_sensitive)
        );
        assert!(detail.len() <= 300);
        assert_eq!(detail, "bad\u{fffd}\u{fffd}[31mnetwork\u{fffd}");
    }

    #[test]
    #[cfg(unix)]
    fn long_worktree_path_is_reported_in_full() {
        let long = format!(
            "/worktree/{}/{}/{}/{}",
            "a".repeat(100),
            "b".repeat(100),
            "c".repeat(100),
            "d".repeat(100)
        );
        let rows = retry_with(
            vec![entry(
                &long,
                SyncState::Failed {
                    reason: "old failure".into(),
                },
            )],
            &|_| true,
            &mut |_| Ok(()),
        );
        assert_eq!(rows[0].outcome, RetryOutcome::Pulled);
        assert_eq!(rows[0].worktree, long);
        let json = serde_json::to_value(&rows).unwrap();
        assert_eq!(json[0]["worktree"], long);
        assert!(teardown_hint(&rows[0]).contains(&shell_quote(&long)));
    }

    #[test]
    #[cfg(unix)]
    fn retry_json_preserves_identifier_controls_and_hints_quote_or_explain_paths() {
        let path_with_tab = "/worktree/has\ttab";
        let rows = retry_with(
            vec![
                entry(
                    "/worktree/with spaces",
                    SyncState::Failed {
                        reason: "old failure".into(),
                    },
                ),
                entry(
                    path_with_tab,
                    SyncState::Failed {
                        reason: "old failure".into(),
                    },
                ),
            ],
            &|_| true,
            &mut |_| Ok(()),
        );

        let json = serde_json::to_value(&rows).unwrap();
        assert_eq!(json[1]["worktree"], path_with_tab);
        assert_eq!(
            teardown_hint(&rows[0]),
            "sandbox sprite-1 is kept; thegn env down --worktree '/worktree/with spaces' removes it"
        );
        let hint = teardown_hint(&rows[1]);
        assert!(hint.contains("terminal-sensitive characters"), "{hint}");
        assert!(!hint.contains(path_with_tab), "{hint:?}");
    }

    #[test]
    fn summary_line_table() {
        let row = |outcome| RetryRow {
            worktree: "/worktree/a".into(),
            env: "remote".into(),
            sandbox: "sprite-1".into(),
            outcome,
            detail: None,
        };
        let cases = [
            (vec![], "no failed pull-backs"),
            (
                vec![row(RetryOutcome::Pulled), row(RetryOutcome::Pulled)],
                "pull-backs: 2 pulled, 0 still failing, 0 skipped",
            ),
            (
                vec![
                    row(RetryOutcome::Pulled),
                    row(RetryOutcome::Failed),
                    row(RetryOutcome::Skipped),
                ],
                "pull-backs: 1 pulled, 1 still failing, 1 skipped",
            ),
            (
                vec![row(RetryOutcome::Skipped), row(RetryOutcome::Skipped)],
                "pull-backs: 0 pulled, 0 still failing, 2 skipped",
            ),
        ];

        for (rows, expected) in cases {
            let report = RetryReport {
                rows,
                unreadable: Vec::new(),
            };
            assert_eq!(summary_line(&report), expected);
        }
    }

    #[test]
    fn summary_line_counts_unreadable_journal_entries() {
        let report = RetryReport {
            rows: Vec::new(),
            unreadable: vec!["aa.json".into(), "bb.json".into()],
        };

        assert_eq!(
            summary_line(&report),
            "no failed pull-backs; 2 journal entries unreadable"
        );
    }

    #[test]
    fn retry_failed_retries_readable_entries_despite_a_corrupt_one() {
        let temp = tempfile::tempdir().unwrap();
        let path = "/worktrees/retry-me";
        thegn_svc::sync_journal::record_at(
            temp.path(),
            &entry(
                path,
                SyncState::Failed {
                    reason: "previous pull failed".into(),
                },
            ),
        )
        .unwrap();
        let corrupt = temp.path().join("0000000000000000000000000000000f.json");
        std::fs::write(&corrupt, b"{").unwrap();
        let mut attempted = Vec::new();

        let report = retry_failed_at(temp.path(), &|_| true, &mut |worktree| {
            attempted.push(worktree.to_owned());
            Err("deterministic local target failure".to_owned())
        })
        .expect("one corrupt entry must not fail the listing");

        assert_eq!(attempted, [path]);
        assert_eq!(report.rows.len(), 1);
        assert_eq!(report.rows[0].worktree, path);
        assert_eq!(report.rows[0].outcome, RetryOutcome::Failed);
        assert_eq!(report.unreadable, ["0000000000000000000000000000000f.json"]);
        let lines = unreadable_lines(&report.unreadable);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("0000000000000000000000000000000f.json"));
    }

    #[test]
    fn unreadable_line_escapes_bidi_and_invisible_format_characters() {
        let line = unreadable_line(std::path::Path::new(
            "/journal/bad\u{202e}name\u{200b}.json",
        ));

        assert!(line.contains("bad\\u{202e}name\\u{200b}.json"));
        assert!(
            !line
                .chars()
                .any(thegn_core::terminal_text::is_terminal_sensitive)
        );
    }

    #[test]
    fn unreadable_lines_escape_controls_and_keep_long_basenames_whole() {
        let name = format!("{}.json\n", "a".repeat(240));
        let mut long_root = std::path::PathBuf::from("/");
        let root_component = "x".repeat(100);
        for _ in 0..3 {
            long_root.push(root_component.as_str());
        }
        let lines = [
            unreadable_line(&long_root.join(&name)),
            unreadable_line(&long_root.join("bad\u{1b}name.json")),
        ];

        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains(&escape_filename(&name)));
        assert!(lines[0].ends_with("inspect or remove it"));
        assert!(lines[1].contains("bad\\u{1b}name.json"));
        assert!(!lines[0].contains(root_component.as_str()));
        assert!(!lines.iter().any(|line| line.chars().any(char::is_control)));
    }

    #[test]
    fn clap_parses_env_sync_retry() {
        let cli = crate::Cli::try_parse_from(["thegn", "env", "sync-retry", "--json"])
            .expect("env sync-retry should parse");
        assert!(matches!(
            cli.command,
            Some(crate::Command::Env {
                action: crate::cmd::env::Action::SyncRetry { json: true }
            })
        ));
    }
}
