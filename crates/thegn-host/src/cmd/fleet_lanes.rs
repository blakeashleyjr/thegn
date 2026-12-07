//! Queue and inspect durable agent lane jobs.

use anyhow::{Context, Result};
use std::path::PathBuf;
use thegn_core::db::{Db, LaneRow, NewLane};
use thegn_core::outln;
use thegn_core::lane_status::{StatusLane, StatusReport, lane_status};
use thegn_core::pipeline_report::display_cell;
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
        Action::Status { queue, json } => status(queue.as_deref(), json),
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
    if let Some(row) = db.lane_for_issue(queue, spec.issue)? {
        return Ok((row, false));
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

fn status(queue: Option<&str>, json: bool) -> Result<()> {
    let rows = Db::open()?.lanes(queue)?;
    let report = lane_status(&rows, thegn_core::util::now_ms());
    if json {
        return super::emit_json(&report);
    }
    outln!("{}", render_status(&report));
    Ok(())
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
    let model = lane.model.as_deref().unwrap_or("-");
    let reviewer = lane.reviewer.as_deref().unwrap_or("-");
    let optional = |value: Option<&str>| value.map(display_cell).unwrap_or_else(|| "-".into());
    let landed = lane
        .landed
        .map(|value| value.to_string())
        .unwrap_or_else(|| "-".into());
    format!(
        "#{:<5} {:<10} {:<22} {:<23} {:<5} {:<10} {:<10} {:<6} {}",
        lane.id,
        display_cell(&lane.state),
        display_cell(&lane.issue),
        format!("{}>{}", display_cell(model), display_cell(reviewer)),
        lane.commits_ahead
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".into()),
        optional(lane.verdict.as_deref()),
        optional(lane.verify.as_deref()),
        landed,
        optional(lane.report_line.as_deref())
    )
}

fn fit_status_line(line: &str, width: usize) -> String {
    if UnicodeWidthStr::width(line) <= width {
        return line.to_owned();
    }
    let suffix = "…";
    let limit = width.saturating_sub(UnicodeWidthStr::width(suffix));
    let mut fitted = String::new();
    let mut columns = 0;
    for character in line.chars() {
        let character_width = UnicodeWidthStr::width(character.to_string().as_str());
        if columns + character_width > limit {
            break;
        }
        fitted.push(character);
        columns += character_width;
    }
    fitted.push_str(suffix);
    fitted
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
    use super::{enqueue, resolve_brief_file};
    use super::{fit_status_line, parse_spec, render_row_text, render_status};
    use clap::Parser;
    use thegn_core::db::{Db, LaneRow};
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
        report.lanes[0].issue = "issue-name-that-is-far-too-long-to-fit-in-a-terminal-column".into();
        report.lanes[0].report_line = Some("long report note ".repeat(30));
        let output = render_status(&report);
        assert!(output.lines().all(|line| UnicodeWidthStr::width(line) <= 120));
        assert!(UnicodeWidthStr::width(&fit_status_line(&"界".repeat(200), 120)) <= 120);
    }
}
