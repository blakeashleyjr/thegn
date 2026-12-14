//! Queue and inspect durable agent lane jobs.

use anyhow::{Context, Result};
use std::path::PathBuf;
use thegn_core::db::{Db, LaneRow, NewLane};
use thegn_core::lane_status::{StatusLane, StatusReport, lane_status};
use thegn_core::outln;
use thegn_core::pipeline_report::{display_cell, display_clip};
use unicode_width::UnicodeWidthStr;

#[derive(clap::Subcommand, Clone)]
pub enum Action {
    /// Add one issue to the durable lane queue.
    Add {
        /// ISSUE[:model[:reviewer[:base]]]. Repeated queue/issue attempts are
        /// idempotent.
        issue: String,
        /// Queue name (default: `default`).
        #[arg(long)]
        queue: Option<String>,
        /// Brief file to use when a runner claims this lane.
        #[arg(long)]
        brief_file: Option<PathBuf>,
        /// Higher values are selected first by the runner.
        #[arg(long, default_value_t = 0)]
        priority: i64,
    },
    /// List durable lane attempts.
    List {
        /// Restrict the listing to one queue.
        #[arg(long)]
        queue: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Show one durable lane attempt.
    Show {
        id: i64,
        #[arg(long)]
        json: bool,
    },
    /// Summarize durable lane state and available projections.
    Status {
        /// Restrict the report to one queue.
        #[arg(long)]
        queue: Option<String>,
        /// Refresh the report when durable lane rows change.
        #[arg(long)]
        watch: bool,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LaneSpec<'a> {
    issue: &'a str,
    model: Option<&'a str>,
    reviewer: Option<&'a str>,
    base: Option<&'a str>,
}

fn parse_spec(value: &str) -> Result<LaneSpec<'_>> {
    let parts: Vec<&str> = value.split(':').collect();
    anyhow::ensure!(
        (1..=4).contains(&parts.len()),
        "expected ISSUE[:model[:reviewer[:base]]]"
    );
    anyhow::ensure!(!parts[0].trim().is_empty(), "issue must not be empty");
    Ok(LaneSpec {
        issue: parts[0],
        model: parts.get(1).copied().filter(|part| !part.is_empty()),
        reviewer: parts.get(2).copied().filter(|part| !part.is_empty()),
        base: parts.get(3).copied().filter(|part| !part.is_empty()),
    })
}

pub fn run(action: Action) -> Result<()> {
    match action {
        Action::Add {
            issue,
            queue,
            brief_file,
            priority,
        } => add(
            &issue,
            queue.as_deref().unwrap_or("default"),
            brief_file,
            priority,
        ),
        Action::List { queue, json } => list(queue.as_deref(), json),
        Action::Show { id, json } => show(id, json),
        Action::Status { queue, watch, json } => status(queue.as_deref(), watch, json),
    }
}

fn add(issue: &str, queue: &str, brief_file: Option<PathBuf>, priority: i64) -> Result<()> {
    let spec = parse_spec(issue)?;
    anyhow::ensure!(!queue.trim().is_empty(), "queue must not be empty");
    let db = Db::open()?;
    let (row, inserted) = enqueue(&db, spec, queue, brief_file.as_deref(), priority)?;
    let message = format!(
        "{} lane {} ({}) in queue {}",
        if inserted { "Queued" } else { "Already queued" },
        row.id,
        display_cell(&row.issue),
        display_cell(&row.queue)
    );
    outln!("{message}");
    Ok(())
}

fn enqueue(
    db: &Db,
    spec: LaneSpec<'_>,
    queue: &str,
    brief_file: Option<&std::path::Path>,
    priority: i64,
) -> Result<(LaneRow, bool)> {
    // One queue name per queue: surrounding whitespace must not split
    // idempotency (`--queue "default "` is the `default` queue).
    let queue = queue.trim();
    anyhow::ensure!(!queue.is_empty(), "queue must not be empty");
    if let Some(row) = db.lane_for_issue(queue, spec.issue)? {
        return Ok((row, false));
    }
    // Rows written before queue normalization may retain padding. Treat those
    // durable identities as the canonical queue too, so an upgrade does not
    // create a duplicate attempt and queued event.
    for existing in db
        .lanes(None)?
        .into_iter()
        .filter(|row| row.queue.trim() == queue)
    {
        if let Some(row) = db.lane_for_issue(&existing.queue, spec.issue)? {
            return Ok((row, false));
        }
    }
    let brief_path = brief_file.map(resolve_brief_file).transpose()?;
    db.add_lane(NewLane {
        queue,
        issue: spec.issue,
        model: spec.model,
        reviewer: spec.reviewer,
        base: spec.base,
        brief_path: brief_path.as_deref(),
        priority,
    })
}

fn resolve_brief_file(path: &std::path::Path) -> Result<String> {
    let canonical = path
        .canonicalize()
        .with_context(|| format!("resolve brief file {}", path.display()))?;
    anyhow::ensure!(canonical.is_file(), "brief path must be a regular file");
    Ok(canonical
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("brief path is not representable as UTF-8"))?
        .to_owned())
}

fn list(queue: Option<&str>, json: bool) -> Result<()> {
    let rows = Db::open()?.lanes(queue)?;
    if json {
        return super::emit_json(&rows);
    }
    if rows.is_empty() {
        outln!("Lane queue is empty.");
        return Ok(());
    }
    for row in rows {
        render_row(&row);
    }
    Ok(())
}

fn show(id: i64, json: bool) -> Result<()> {
    let row = Db::open()?
        .lane(id)?
        .ok_or_else(|| super::NotFound(format!("lane {id}")))?;
    if json {
        return super::emit_json(&row);
    }
    render_row(&row);
    Ok(())
}

fn status_snapshot(queue: Option<&str>) -> Result<StatusReport> {
    let Some(db) = Db::open_read_only_current()? else {
        return Ok(lane_status(&[], thegn_core::util::now_ms()));
    };
    status_from_db(&db, queue)
}

fn status_from_db(db: &Db, queue: Option<&str>) -> Result<StatusReport> {
    let rows = db.lanes(queue)?;
    let mut report = lane_status(&rows, thegn_core::util::now_ms());
    for (row, lane) in rows.iter().zip(&mut report.lanes) {
        let notes = row
            .dispatch_id
            .map(|dispatch_id| db.newest_dispatch_notes(dispatch_id, None, 1))
            .transpose()?;
        if let Some(note) = notes.and_then(|notes| notes.into_iter().last()) {
            lane.report_line = Some(display_clip(&note.text, 240));
        }
    }
    Ok(report)
}

fn durable_snapshot(report: &StatusReport) -> StatusReport {
    let mut snapshot = report.clone();
    snapshot.generated_ms = 0;
    snapshot
}

fn status(queue: Option<&str>, watch: bool, json: bool) -> Result<()> {
    let mut previous = None;
    loop {
        let report = status_snapshot(queue)?;
        let snapshot = durable_snapshot(&report);
        let rendered = if json {
            super::serialize_terminal_json(&report)?
        } else {
            render_status(&report)
        };
        if !watch || previous.as_ref() != Some(&snapshot) {
            outln!("{rendered}");
            previous = Some(snapshot);
        }
        if !watch {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

fn render_status(report: &StatusReport) -> String {
    let mut lines = vec![format!(
        "Lanes: queued {} | running {} | done {} | failed {} | rejected {} | interrupted {}",
        report.counts.queued,
        report.counts.running,
        report.counts.done,
        report.counts.failed,
        report.counts.rejected,
        report.counts.interrupted
    )];
    lines.push(
        "ID     STATE      ISSUE                  MODEL>REVIEWER          AHEAD VERDICT    VERIFY     LANDED REPORT"
            .into(),
    );
    lines.extend(report.lanes.iter().map(render_status_lane));
    lines
        .into_iter()
        .map(|line| fit_status_line(&line, 120))
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_status_lane(lane: &StatusLane) -> String {
    // Fixed field budgets preserve the useful columns at the 120-column cap.
    let id = display_clip(&format!("#{}", lane.id), 7);
    let state = display_clip(&lane.state, 9);
    let issue = display_clip(&lane.issue, 15);
    let model = display_clip(lane.model.as_deref().unwrap_or("-"), 8);
    let reviewer = display_clip(lane.reviewer.as_deref().unwrap_or("-"), 8);
    let ahead = lane
        .commits_ahead
        .map(|value| value.to_string())
        .unwrap_or_else(|| "-".into());
    let optional = |value: Option<&str>, width| {
        value
            .map(|text| display_clip(text, width))
            .unwrap_or_else(|| "-".into())
    };
    let verdict = optional(lane.verdict.as_deref(), 9);
    let verify = optional(lane.verify.as_deref(), 9);
    let landed = lane
        .landed
        .map(|value| value.to_string())
        .unwrap_or_else(|| "-".into());
    let report = optional(lane.report_line.as_deref(), 24);
    format!(
        "{id:<7} {state:<10} {issue:<16} {model:>8}>{reviewer:<8} {ahead:>5} {verdict:<10} {verify:<10} {landed:<6} {report}"
    )
}

fn fit_status_line(line: &str, width: usize) -> String {
    display_clip(line, width)
}

fn render_row(row: &LaneRow) {
    outln!("{}", render_row_text(row));
}

fn render_row_text(row: &LaneRow) -> String {
    let optional = |value: &Option<String>| {
        value
            .as_deref()
            .map(display_cell)
            .unwrap_or_else(|| "-".to_owned())
    };
    format!(
        "#{:<6} {:<12} {:<18} queue={} priority={}",
        row.id,
        display_cell(&row.state),
        display_cell(&row.issue),
        display_cell(&row.queue),
        row.priority
    ) + &format!(
        " model={} reviewer={} base={}",
        optional(&row.model),
        optional(&row.reviewer),
        optional(&row.base)
    )
}

#[cfg(test)]
mod tests {
    use super::{durable_snapshot, enqueue, resolve_brief_file, status_from_db};
    use super::{fit_status_line, parse_spec, render_row_text, render_status};
    use clap::Parser;
    use thegn_core::db::{Db, LaneRow, NewLane};
    use thegn_core::lane_status::lane_status;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn parses_lane_issue_and_optional_model_reviewer_base() {
        assert_eq!(
            parse_spec("THE-123:coder:reviewer:tg/base").unwrap(),
            super::LaneSpec {
                issue: "THE-123",
                model: Some("coder"),
                reviewer: Some("reviewer"),
                base: Some("tg/base"),
            }
        );
        assert_eq!(
            parse_spec("THE-123").unwrap(),
            super::LaneSpec {
                issue: "THE-123",
                model: None,
                reviewer: None,
                base: None,
            }
        );
        assert_eq!(
            parse_spec("THE-123::reviewer").unwrap().reviewer,
            Some("reviewer")
        );
    }

    #[test]
    fn rejects_empty_issue_and_extra_spec_fields() {
        assert!(parse_spec(":coder").is_err());
        assert!(parse_spec("THE-123:a:b:c:d").is_err());
    }

    #[test]
    fn fleet_lanes_cli_parses_add_list_and_show_forms() {
        for args in [
            vec!["thegn", "fleet", "lanes", "add", "THE-123:coder"],
            vec!["thegn", "fleet", "lanes", "list", "--json"],
            vec!["thegn", "fleet", "lanes", "show", "17", "--json"],
            vec!["thegn", "fleet", "lanes", "status", "--queue", "default"],
            vec![
                "thegn", "fleet", "lanes", "status", "--queue", "default", "--watch",
            ],
        ] {
            crate::Cli::try_parse_from(args).expect("lane CLI form parses");
        }
    }

    #[test]
    fn human_row_output_escapes_persisted_terminal_controls_and_shows_selections() {
        let row = LaneRow {
            id: 7,
            queue: "q\nforged".into(),
            issue: "THE-1\u{1b}[31m".into(),
            model: Some("coder".into()),
            reviewer: Some("reviewer".into()),
            base: Some("tg/base".into()),
            worktree: None,
            branch: None,
            state: "queued".into(),
            dispatch_id: None,
            pgid: None,
            started_ms: None,
            ended_ms: None,
            attempt: 0,
            brief_path: None,
            priority: 4,
            created_ms: 1,
        };
        let output = render_row_text(&row);
        assert!(!output.contains('\n'));
        assert!(!output.contains('\u{1b}'));
        assert!(output.contains("coder"));
        assert!(output.contains("reviewer"));
        assert!(output.contains("tg/base"));
        assert!(output.contains('\u{fffd}'));
    }

    #[test]
    fn repeated_enqueue_returns_row_after_brief_is_removed() {
        let db = Db::open_memory().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let brief = temp.path().join("brief.md");
        std::fs::write(&brief, "brief").unwrap();
        let spec = parse_spec("THE-2963:coder:reviewer:tg/base").unwrap();
        let (first, inserted) = enqueue(&db, spec, "default", Some(&brief), 0).unwrap();
        assert!(inserted);
        std::fs::remove_file(&brief).unwrap();
        let (again, inserted) = enqueue(&db, spec, "default", Some(&brief), 0).unwrap();
        assert!(!inserted);
        assert_eq!(again.id, first.id);
    }

    #[test]
    fn queue_whitespace_does_not_split_idempotency() {
        // Regression (THE-3296): the queue was stored untrimmed, so
        // `--queue "default "` and `--queue default` queued one issue twice.
        let db = Db::open_memory().unwrap();
        let spec = parse_spec("THE-2963").unwrap();
        let (first, inserted) = enqueue(&db, spec, "default ", None, 0).unwrap();
        assert!(inserted);
        assert_eq!(first.queue, "default");
        let (again, inserted) = enqueue(&db, spec, " default", None, 0).unwrap();
        assert!(!inserted);
        assert_eq!(again.id, first.id);
        assert!(enqueue(&db, spec, "   ", None, 0).is_err());
    }

    #[test]
    fn enqueue_finds_pre_normalization_padded_queue_identity() {
        let db = Db::open_memory().unwrap();
        let (seeded, inserted) = db
            .add_lane(NewLane {
                queue: "default ",
                issue: "THE-2963",
                model: None,
                reviewer: None,
                base: None,
                brief_path: None,
                priority: 0,
            })
            .unwrap();
        assert!(inserted);

        let (again, inserted) =
            enqueue(&db, parse_spec("THE-2963").unwrap(), "default", None, 0).unwrap();
        assert!(!inserted);
        assert_eq!(again.id, seeded.id);
        assert_eq!(again.queue, "default ");
        assert_eq!(db.lanes(None).unwrap().len(), 1);
    }

    #[test]
    fn a_directory_is_not_a_valid_brief_file() {
        let temp = tempfile::tempdir().unwrap();
        assert!(resolve_brief_file(temp.path()).is_err());
    }

    #[test]
    fn human_status_lines_stay_within_120_columns_for_long_ids_and_notes() {
        let row = LaneRow {
            id: i64::MAX,
            queue: "default".into(),
            issue: "THE-2973".into(),
            model: Some("coder".into()),
            reviewer: Some("reviewer".into()),
            base: None,
            worktree: None,
            branch: None,
            state: "running".into(),
            dispatch_id: None,
            pgid: None,
            started_ms: None,
            ended_ms: None,
            attempt: 0,
            brief_path: None,
            priority: 0,
            created_ms: 1,
        };
        let mut report = lane_status(&[row], 1);
        report.lanes[0].issue =
            "issue-name-that-is-far-too-long-to-fit-in-a-terminal-column".into();
        report.lanes[0].report_line = Some("long report note ".repeat(30));
        let output = render_status(&report);
        assert!(
            output
                .lines()
                .all(|line| UnicodeWidthStr::width(line) <= 120)
        );
        assert!(UnicodeWidthStr::width(fit_status_line(&"界".repeat(200), 120).as_str()) <= 120);
        report.lanes[0].issue = "x".repeat(200);
        report.lanes[0].model = Some("model".repeat(80));
        report.lanes[0].verdict = Some("approved".into());
        report.lanes[0].verify = Some("passed".into());
        let output = render_status(&report);
        assert!(output.contains("running"));
        assert!(output.contains("reviewer"));
        assert!(output.contains("approved"));
        assert!(output.contains("passed"));
        assert!(
            output
                .lines()
                .all(|line| UnicodeWidthStr::width(line) <= 120)
        );
        report.lanes[0].issue = "❤\u{fe0f}".repeat(80);
        report.lanes[0].model = Some("❤\u{fe0f}".repeat(80));
        assert!(
            render_status(&report)
                .lines()
                .all(|line| UnicodeWidthStr::width(line) <= 120)
        );
    }

    #[test]
    fn status_reads_on_disk_rows_across_queues_and_omits_unavailable_projections() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("state.db");
        let db = Db::open_at(&path).unwrap();
        let mut ids = Vec::new();
        for (index, (queue, state)) in [
            ("alpha", "queued"),
            ("alpha", "running"),
            ("alpha", "done"),
            ("beta", "failed"),
            ("beta", "rejected"),
            ("beta", "interrupted"),
        ]
        .into_iter()
        .enumerate()
        {
            let (row, _) = db
                .add_lane(thegn_core::db::NewLane {
                    queue,
                    issue: &format!("THE-{}", index + 1),
                    model: Some("coder"),
                    reviewer: Some("reviewer"),
                    base: None,
                    brief_path: None,
                    priority: 0,
                })
                .unwrap();
            ids.push(row.id);
        }
        let fixture = rusqlite::Connection::open(&path).unwrap();
        for (id, (_, state)) in ids.iter().zip([
            ("alpha", "queued"),
            ("alpha", "running"),
            ("alpha", "done"),
            ("beta", "failed"),
            ("beta", "rejected"),
            ("beta", "interrupted"),
        ]) {
            fixture
                .execute("UPDATE lanes SET state=?1 WHERE id=?2", (state, id))
                .unwrap();
        }
        drop(fixture);
        drop(db);
        let db = Db::open_read_only_current_at(&path).unwrap().unwrap();
        let report = status_from_db(&db, None).unwrap();
        assert_eq!(report.lanes.len(), 6);
        assert_eq!(report.counts.queued, 1);
        assert_eq!(report.counts.running, 1);
        assert_eq!(report.counts.done, 1);
        assert_eq!(report.counts.failed, 1);
        assert_eq!(report.counts.rejected, 1);
        assert_eq!(report.counts.interrupted, 1);
        let selected = status_from_db(&db, Some("beta")).unwrap();
        assert_eq!(selected.lanes.len(), 3);
        assert_eq!(selected.counts.failed, 1);
        assert_eq!(selected.counts.rejected, 1);
        assert_eq!(selected.counts.interrupted, 1);
        assert!(selected.lanes.iter().all(|lane| lane.queue == "beta"));
        let json = serde_json::to_value(report).unwrap();
        for projection in ["verify", "verdict", "commits_ahead", "landed"] {
            assert!(json["lanes"][0].get(projection).is_none());
        }
    }

    #[test]
    fn missing_read_only_database_stays_absent() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("missing.db");
        assert!(Db::open_read_only_current_at(&path).unwrap().is_none());
        assert!(!path.exists());
    }

    #[test]
    fn status_includes_a_sanitized_bounded_note_only_for_linked_rows() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("state.db");
        let db = Db::open_at(&path).unwrap();
        let (linked, _) = db
            .add_lane(thegn_core::db::NewLane {
                queue: "default",
                issue: "THE-1",
                model: None,
                reviewer: None,
                base: None,
                brief_path: None,
                priority: 0,
            })
            .unwrap();
        let (unlinked, _) = db
            .add_lane(thegn_core::db::NewLane {
                queue: "default",
                issue: "THE-2",
                model: None,
                reviewer: None,
                base: None,
                brief_path: None,
                priority: 0,
            })
            .unwrap();
        let fixture = rusqlite::Connection::open(&path).unwrap();
        fixture.execute(
            "INSERT INTO agent_dispatches (issue_id, worktree_path, agent_name, dispatched_at_ms) VALUES ('THE-1', '/tmp/lane', 'worker', 1)",
            [],
        ).unwrap();
        let dispatch_id = fixture.last_insert_rowid();
        fixture.execute(
            "INSERT INTO agent_dispatch_notes (dispatch_id, created_at_ms, text) VALUES (?1, 2, ?2)",
            rusqlite::params![dispatch_id, format!("panic\u{1b}[31m {}", "detail".repeat(200))],
        ).unwrap();
        fixture
            .execute(
                "UPDATE lanes SET dispatch_id=?1 WHERE id=?2",
                (dispatch_id, linked.id),
            )
            .unwrap();
        drop(fixture);
        drop(db);
        let db = Db::open_read_only_current_at(&path).unwrap().unwrap();

        let report = status_from_db(&db, None).unwrap();
        let linked_lane = report
            .lanes
            .iter()
            .find(|lane| lane.id == linked.id)
            .unwrap();
        let note = linked_lane.report_line.as_deref().unwrap();
        assert!(!note.contains('\u{1b}'));
        assert!(note.contains('\u{fffd}'));
        assert!(UnicodeWidthStr::width(note) <= 240);
        let unlinked_lane = report
            .lanes
            .iter()
            .find(|lane| lane.id == unlinked.id)
            .unwrap();
        assert!(unlinked_lane.report_line.is_none());
    }

    #[test]
    fn watch_snapshot_changes_when_durable_lane_rows_change() {
        let db = Db::open_memory().unwrap();
        let first = status_from_db(&db, Some("default")).unwrap();
        db.add_lane(thegn_core::db::NewLane {
            queue: "default",
            issue: "THE-42",
            model: None,
            reviewer: None,
            base: None,
            brief_path: None,
            priority: 0,
        })
        .unwrap();
        let second = status_from_db(&db, Some("default")).unwrap();
        assert_ne!(durable_snapshot(&first), durable_snapshot(&second));
        let mut timestamp_only = second.clone();
        timestamp_only.generated_ms += 1;
        assert_eq!(durable_snapshot(&second), durable_snapshot(&timestamp_only));
    }
}
