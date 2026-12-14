//! Queue and inspect durable agent lane jobs.

use anyhow::{Context, Result};
use std::path::PathBuf;
use thegn_core::db::{Db, LaneRow, NewLane};
use thegn_core::outln;
use thegn_core::pipeline_report::display_cell;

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
    use super::{parse_spec, render_row_text};
    use clap::Parser;
    use thegn_core::db::{Db, LaneRow, NewLane};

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
}
