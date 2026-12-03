//! Queue and inspect durable agent lane jobs.

use anyhow::{Context, Result};
use std::path::PathBuf;
use thegn_core::db::{Db, LaneRow};
use thegn_core::outln;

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
}

#[derive(Debug, PartialEq, Eq)]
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
    }
}

fn add(issue: &str, queue: &str, brief_file: Option<PathBuf>, priority: i64) -> Result<()> {
    let spec = parse_spec(issue)?;
    anyhow::ensure!(!queue.trim().is_empty(), "queue must not be empty");
    let brief_path = brief_file
        .map(|path| {
            path.canonicalize()
                .with_context(|| format!("resolve brief file {}", path.display()))
                .map(|canonical| canonical.to_string_lossy().into_owned())
        })
        .transpose()?;
    let db = Db::open()?;
    let (row, inserted) = db.add_lane(
        queue,
        spec.issue,
        spec.model,
        spec.reviewer,
        spec.base,
        brief_path.as_deref(),
        priority,
    )?;
    outln!(
        "{} lane {} ({}) in queue {}",
        if inserted { "Queued" } else { "Already queued" },
        row.id,
        row.issue,
        row.queue
    );
    Ok(())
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

fn render_row(row: &LaneRow) {
    outln!(
        "#{:<6} {:<12} {:<18} queue={} priority={}",
        row.id,
        row.state,
        row.issue,
        row.queue,
        row.priority
    );
}

#[cfg(test)]
mod tests {
    use super::parse_spec;
    use clap::Parser;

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
        ] {
            crate::Cli::try_parse_from(args).expect("lane CLI form parses");
        }
    }
}
