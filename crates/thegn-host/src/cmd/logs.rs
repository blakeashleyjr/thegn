//! `thegn logs` — plugin/script API for reading the thegn log file.
//!
//! Reads the plain-text log files directly from disk; does not require a running host.

#![allow(clippy::disallowed_macros)]

use clap::Subcommand;
use thegn_core::log_view::{LogLevel, LogLine, parse_log_line};

#[derive(Subcommand, Clone)]
pub enum Action {
    /// Tail the thegn log (like `tail -n N`, but with filtering).
    Tail {
        /// Output the last N lines (after filtering).
        #[arg(long, short = 'n', default_value = "50")]
        lines: usize,
        /// Minimum log level to show (error, warn, info, debug, trace).
        #[arg(long, short = 'l')]
        level: Option<String>,
        /// Case-insensitive substring filter on the full log line.
        #[arg(long, short = 'f')]
        filter: Option<String>,
        /// Show lines with this process run id (`run=<id>`) from either plain-text log file.
        #[arg(long)]
        run: Option<String>,
        /// Output as JSON (one object per line).
        #[arg(long)]
        json: bool,
        /// Print the log file path and exit.
        #[arg(long)]
        path: bool,
    },
    /// Count log lines, optionally filtered.
    Count {
        /// Minimum log level to count (error, warn, info, debug, trace).
        #[arg(long, short = 'l')]
        level: Option<String>,
        /// Case-insensitive substring filter.
        #[arg(long, short = 'f')]
        filter: Option<String>,
    },
}

pub fn run(cfg: &thegn_core::config::Config, action: Action) -> anyhow::Result<()> {
    match action {
        Action::Tail {
            lines,
            level,
            filter,
            run,
            json,
            path,
        } => {
            let log_path = thegn_core::log_view::log_file_path(&cfg.log);
            if path {
                println!("{}", log_path.display());
                return Ok(());
            }
            let daemon_path = log_path.with_file_name(DAEMON_LOG_FILE);
            if log_entry_missing(&log_path)
                && (run.is_none() || log_entry_missing(&daemon_path))
            {
                eprintln!(
                    "log file not found: {} (set THEGN_LOG to enable logging)",
                    log_path.display()
                );
                return Ok(());
            }

            let threshold = parse_level(level.as_deref())?;
            let filter_lc = filter.map(|f| f.to_lowercase());
            let (filtered, read_errors) = tail_entries(
                &log_path,
                threshold,
                filter_lc.as_deref(),
                run.as_deref(),
                lines,
            )?;
            for (path, error) in read_errors {
                eprintln!("could not read log file {}: {error}", path.display());
            }
            for l in &filtered {
                println!("{}", tail_output(l, json));
            }
        }
        Action::Count { level, filter } => {
            let log_path = thegn_core::log_view::log_file_path(&cfg.log);
            if log_entry_missing(&log_path) {
                println!("0");
                return Ok(());
            }

            let threshold = parse_level(level.as_deref())?;
            let filter_lc = filter.map(|f| f.to_lowercase());
            let count = count_entries(&log_path, threshold, filter_lc.as_deref())?;
            println!("{count}");
        }
    }
    Ok(())
}

fn entry_matches(l: &LogLine, threshold: Option<LogLevel>, filter_lc: Option<&str>) -> bool {
    threshold.is_none_or(|thr| l.level <= thr)
        && filter_lc.is_none_or(|f| l.raw.to_lowercase().contains(f))
}

/// The last `lines` matching entries of `log_path`. With `run`, the daemon's
/// sibling file is read too and both are merged by timestamp. Each process
/// stamps its own run id; a missing file contributes no entries, and an
/// unreadable file is reported while the readable file still contributes.
#[allow(clippy::type_complexity)]
fn tail_entries(
    log_path: &std::path::Path,
    threshold: Option<LogLevel>,
    filter_lc: Option<&str>,
    run: Option<&str>,
    lines: usize,
) -> std::io::Result<(Vec<LogLine>, Vec<(std::path::PathBuf, String)>)> {
    let mut read_errors = Vec::new();
    let entries = if run.is_some() {
        let host = read_run_source(log_path, &mut read_errors);
        let daemon_path = log_path.with_file_name(DAEMON_LOG_FILE);
        let daemon = read_run_source(&daemon_path, &mut read_errors);
        merge_by_timestamp(host, daemon)
    } else {
        read_entries(log_path)?
    };
    let mut filtered: Vec<_> = entries
        .into_iter()
        .filter(|l| {
            entry_matches(l, threshold, filter_lc)
                && run.is_none_or(|r| {
                    thegn_core::log_view::line_run_id(
                        l.raw.split('\n').next().unwrap_or_default(),
                    ) == Some(r)
                })
        })
        .collect();
    let start = filtered.len().saturating_sub(lines);
    Ok((filtered.split_off(start), read_errors))
}

/// Read one of the optional sources for `tail --run`, preserving errors for
/// the caller to report without discarding entries from its sibling source.
fn read_run_source(
    path: &std::path::Path,
    read_errors: &mut Vec<(std::path::PathBuf, String)>,
) -> Vec<LogLine> {
    match read_entries(path) {
        Ok(entries) => entries,
        Err(error) => {
            read_errors.push((path.to_path_buf(), error.to_string()));
            Vec::new()
        }
    }
}

/// The number of matching entries in `log_path`.
fn count_entries(
    log_path: &std::path::Path,
    threshold: Option<LogLevel>,
    filter_lc: Option<&str>,
) -> std::io::Result<usize> {
    Ok(read_entries(log_path)?
        .iter()
        .filter(|l| entry_matches(l, threshold, filter_lc))
        .count())
}

/// Parsed entries of one log file; a missing file has none.
fn read_entries(path: &std::path::Path) -> std::io::Result<Vec<LogLine>> {
    match read_log_lossy(path) {
        Ok(content) => Ok(parse_entries(&content)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// True only when the path's leaf entry is genuinely absent. A dangling leaf
/// symlink (or an unreadable parent) is present-but-refused, not a missing log.
fn log_entry_missing(path: &std::path::Path) -> bool {
    matches!(
        std::fs::symlink_metadata(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    )
}

/// The pane daemon's own log file, a sibling of `thegn.log` (see
/// `thegn_core::log_trace::Role::Daemon`).
const DAEMON_LOG_FILE: &str = "thegn-daemon.log";

/// Read a log file, replacing invalid UTF-8 instead of failing: a torn or
/// partial write must not make every other line unreadable. Only a regular
/// file is read: a symlink cannot redirect the log path at another file, and
/// a device or FIFO cannot block or flood the reader.
fn read_log_lossy(path: &std::path::Path) -> std::io::Result<String> {
    use std::io::Read as _;

    let mut file = thegn_core::fsperm::open_regular_file_nofollow(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Parse log content into entries. A valid Brand timestamp is required before
/// a line can start an entry. A line that does not parse as a log
/// record (backtrace frame, pretty-printed error) is a continuation of the
/// previous record and is appended to its `raw` and `message`, so `tail`
/// shows it and `--filter` can match it. Lines before the first record are
/// dropped.
fn parse_entries(content: &str) -> Vec<LogLine> {
    let mut entries: Vec<LogLine> = Vec::new();
    for line in content.lines() {
        if let Some(parsed) = parse_log_line(line).filter(|parsed| {
            chrono::NaiveDateTime::parse_from_str(&parsed.timestamp, "%Y-%m-%dT%H:%M:%S")
                .is_ok()
        }) {
            entries.push(parsed);
        } else if let Some(prev) = entries.last_mut() {
            prev.raw.push('\n');
            prev.raw.push_str(line);
            prev.message.push('\n');
            prev.message.push_str(line);
        }
    }
    entries
}

/// Merge two files' entries into timestamp order. Both sinks write the same
/// fixed-width local timestamp, so string order is time order; the sort is
/// stable, keeping each file's own order for equal timestamps.
fn merge_by_timestamp(mut a: Vec<LogLine>, b: Vec<LogLine>) -> Vec<LogLine> {
    a.extend(b);
    a.sort_by(|x, y| x.timestamp.cmp(&y.timestamp));
    a
}

fn tail_output(line: &LogLine, json: bool) -> String {
    if json {
        let obj = serde_json::json!({
            "timestamp": line.timestamp,
            "level": line.level.label(),
            "target": line.target,
            "message": line.message,
        });
        thegn_core::pipeline_report::json_terminal_safe(&obj.to_string()).into_owned()
    } else {
        // Sanitize each physical line on its own so a multi-line record keeps
        // its line breaks instead of having them replaced.
        line.raw
            .split('\n')
            .map(thegn_core::pipeline_report::display_cell)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn parse_level(s: Option<&str>) -> anyhow::Result<Option<LogLevel>> {
    match s {
        None => Ok(None),
        Some(s) => LogLevel::parse(s).map(Some).ok_or_else(|| {
            anyhow::anyhow!(
                "unknown log level {:?} — use error/warn/info/debug/trace",
                s
            )
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::{DAEMON_LOG_FILE, count_entries, read_entries, tail_entries, tail_output};
    use thegn_core::log_view::{LogLevel, LogLine};

    fn write_logs(host: &[u8], daemon: Option<&[u8]>) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let host_path = dir.path().join("thegn.log");
        std::fs::write(&host_path, host).unwrap();
        if let Some(d) = daemon {
            std::fs::write(dir.path().join(DAEMON_LOG_FILE), d).unwrap();
        }
        (dir, host_path)
    }

    fn raws(lines: &[LogLine]) -> Vec<&str> {
        lines.iter().map(|l| l.raw.as_str()).collect()
    }

    #[test]
    fn tail_run_reads_daemon_log_and_merges_by_timestamp() {
        let host = b"2026-12-12T10:00:01  INFO  thegn::host  proc=host run=r1  host one\n\
2026-12-12T10:00:03  INFO  thegn::host  proc=host run=r1  host two\n\
2026-12-12T10:00:04  INFO  thegn::host  proc=host run=other  unrelated\n";
        let daemon = b"2026-12-12T10:00:00  INFO  thegn::daemon  proc=daemon run=r1  daemon zero\n\
2026-12-12T10:00:02  INFO  thegn::daemon  proc=daemon run=r1  daemon one\n\
2026-12-12T10:00:05  INFO  thegn::daemon  proc=daemon run=d9  daemon only\n";
        let (_dir, path) = write_logs(host, Some(daemon));

        let out = tail_entries(&path, None, None, Some("r1"), 50).unwrap().0;
        let msgs: Vec<_> = out.iter().map(|l| l.message.as_str()).collect();
        assert_eq!(msgs, ["daemon zero", "host one", "daemon one", "host two"]);

        // A daemon-only run is found even though thegn.log has none of it.
        let out = tail_entries(&path, None, None, Some("d9"), 50).unwrap().0;
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].message, "daemon only");

        // Without --run, tail stays on thegn.log alone.
        let out = tail_entries(&path, None, None, None, 50).unwrap().0;
        assert_eq!(out.len(), 3);
        assert!(out.iter().all(|l| l.target == "thegn::host"));
    }

    #[test]
    fn log_reader_refuses_a_symlink_to_another_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("elsewhere.log");
        std::fs::write(
            &target,
            "2026-12-12T10:00:00  INFO  thegn::x  symlink target leaked\n",
        )
        .unwrap();
        let link = dir.path().join("thegn.log");
        match thegn_core::fsperm::create_symlink(&target, &link, false) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                return;
            }
            Err(error) => panic!("create symlink: {error}"),
        }

        let error = read_entries(&link).expect_err("symlink must be refused");
        assert!(!error.to_string().contains("leaked"), "{error}");
        assert!(tail_entries(&link, None, None, None, 50).is_err());
        assert!(count_entries(&link, None, None).is_err());
    }

    #[test]
    fn dangling_symlink_is_unreadable_not_a_missing_log() {
        std::thread::Builder::new()
            .name("logs-dangling-symlink".into())
            .stack_size(16 << 20)
            .spawn(|| {
                let dir = tempfile::tempdir().unwrap();
                let target = dir.path().join("missing-target.log");
                let link = dir.path().join("thegn.log");
                match thegn_core::fsperm::create_symlink(&target, &link, false) {
                    Ok(()) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::Unsupported
                                | std::io::ErrorKind::PermissionDenied
                        ) =>
                    {
                        return;
                    }
                    Err(error) => panic!("create symlink: {error}"),
                }
                let mut cfg = thegn_core::config::Config::default();
                cfg.log.dir = dir.path().to_string_lossy().into_owned();

                let tail = super::Action::Tail {
                    lines: 50,
                    level: None,
                    filter: None,
                    run: None,
                    json: false,
                    path: false,
                };
                let tail_error = super::run(&cfg, tail)
                    .expect_err("dangling symlink leaf must be refused by tail");
                assert!(!tail_error.to_string().is_empty());
                let count_error = super::run(
                    &cfg,
                    super::Action::Count {
                        level: None,
                        filter: None,
                    },
                )
                .expect_err("dangling symlink leaf must be refused by count");
                assert!(!count_error.to_string().is_empty());

                std::fs::remove_file(&link).unwrap();
                super::run(
                    &cfg,
                    super::Action::Count {
                        level: None,
                        filter: None,
                    },
                )
                .expect("absent log still counts zero");
                super::run(
                    &cfg,
                    super::Action::Tail {
                        lines: 50,
                        level: None,
                        filter: None,
                        run: None,
                        json: false,
                        path: false,
                    },
                )
                .expect("absent log still reports missing");
            })
            .expect("spawn logs fixture thread")
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    }

    #[test]
    fn tail_run_works_when_only_the_daemon_log_exists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("thegn.log");
        std::fs::write(
            dir.path().join(DAEMON_LOG_FILE),
            "2026-12-12T10:00:00  INFO  thegn::daemon  proc=daemon run=d1  up\n",
        )
        .unwrap();
        let out = tail_entries(&path, None, None, Some("d1"), 50).unwrap().0;
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn tail_run_keeps_host_matches_when_daemon_log_is_unreadable() {
        let (dir, path) = write_logs(
            b"2026-12-12T10:00:00  INFO  thegn::host  run=h1  host record\n",
            None,
        );
        let daemon_path = dir.path().join(DAEMON_LOG_FILE);
        std::fs::create_dir(&daemon_path).unwrap();

        let (out, errors) = tail_entries(&path, None, None, Some("h1"), 50).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].message, "host record");
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].0, daemon_path);
        assert!(!errors[0].1.is_empty());
    }

    #[test]
    fn continuation_with_log_columns_stays_in_its_parent_record() {
        let (_dir, path) = write_logs(
            concat!(
                "2026-12-12T10:00:00  ERROR thegn::x  request failed\n",
                "Caused by:  ERROR  worker  nested failure\n",
            )
            .as_bytes(),
            None,
        );

        let out = tail_entries(&path, None, None, None, 50).unwrap().0;
        assert_eq!(out.len(), 1);
        assert!(
            out[0]
                .raw
                .contains("Caused by:  ERROR  worker  nested failure")
        );
        assert_eq!(out[0].message.matches("nested failure").count(), 1);
        let hit = tail_entries(&path, None, Some("nested failure"), None, 50)
            .unwrap()
            .0;
        assert_eq!(hit.len(), 1);
        assert_eq!(count_entries(&path, None, Some("nested failure")).unwrap(), 1);
    }

    #[test]
    fn continuation_run_token_does_not_identify_an_empty_header() {
        let (_dir, path) = write_logs(
            b"2026-12-12T10:00:00  INFO  thegn::x  \nrun=r1 detail remains searchable\n",
            None,
        );

        let filtered = tail_entries(&path, None, Some("detail"), None, 50).unwrap().0;
        assert_eq!(filtered.len(), 1);
        assert!(filtered[0].raw.contains("run=r1 detail"));
        let run_match = tail_entries(&path, None, None, Some("r1"), 50).unwrap().0;
        assert!(run_match.is_empty());
    }

    #[test]
    fn tail_and_count_survive_invalid_utf8() {
        let mut host = b"2026-12-12T10:00:00  INFO  thegn::x  before\n".to_vec();
        host.extend_from_slice(b"2026-12-12T10:00:01  WARN  thegn::x  torn \xff write\n");
        host.extend_from_slice(b"2026-12-12T10:00:02  INFO  thegn::x  after\n");
        let (_dir, path) = write_logs(&host, None);

        let out = tail_entries(&path, None, None, None, 50).unwrap().0;
        assert_eq!(out.len(), 3);
        assert_eq!(out[1].message, "torn \u{fffd} write");
        assert_eq!(count_entries(&path, None, None).unwrap(), 3);
        assert_eq!(count_entries(&path, Some(LogLevel::Warn), None).unwrap(), 1);
    }

    #[test]
    fn continuation_lines_attach_to_the_previous_entry() {
        let host = concat!(
            "orphan before any record\n",
            "2026-12-12T10:00:00  ERROR thegn::x  request failed:\n",
            "Error {\n",
            "    kind: DeepCause,\n",
            "}\n",
            "2026-12-12T10:00:01  INFO  thegn::x  next\n",
        )
        .as_bytes();
        let (_dir, path) = write_logs(host, None);

        let out = tail_entries(&path, None, None, None, 50).unwrap().0;
        assert_eq!(out.len(), 2);
        assert_eq!(
            out[0].raw,
            "2026-12-12T10:00:00  ERROR thegn::x  request failed:\nError {\n    kind: DeepCause,\n}"
        );
        assert_eq!(
            out[0].message,
            "request failed:\nError {\n    kind: DeepCause,\n}"
        );
        assert_eq!(out[1].message, "next");

        // --filter matches text that lives only on a continuation line.
        let hit = tail_entries(&path, None, Some("deepcause"), None, 50)
            .unwrap()
            .0;
        assert_eq!(raws(&hit).len(), 1);
        assert!(hit[0].raw.starts_with("2026-12-12T10:00:00  ERROR"));
        assert_eq!(count_entries(&path, None, Some("deepcause")).unwrap(), 1);

        // Human output keeps the line breaks, each physical line sanitized.
        let human = tail_output(&out[0], false);
        assert_eq!(human.lines().count(), 4);
        assert!(human.ends_with("    kind: DeepCause,\n}"));
    }

    #[test]
    fn tail_output_neutralizes_controls_in_human_and_json() {
        let message = "hi \x1b]0;forged\x07 \u{9b}31m \u{202e}x\u{2028}y é 界";
        let line = LogLine {
            timestamp: "2026-10-22T00:00:00Z".into(),
            level: LogLevel::Info,
            target: "thegn::x".into(),
            message: message.into(),
            raw: format!("2026-10-22T00:00:00Z  INFO  thegn::x  {message}"),
        };

        let human = tail_output(&line, false);
        assert!(
            !human
                .chars()
                .any(|c| { c.is_control() || thegn_core::pipeline_report::is_format_control(c) })
        );
        assert!(human.contains('\u{fffd}'));
        assert!(human.contains("é 界"));

        let json = tail_output(&line, true);
        assert!(
            !json
                .chars()
                .any(|c| { c.is_control() || thegn_core::pipeline_report::is_format_control(c) })
        );
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["message"], line.message);
    }

    #[test]
    fn tail_output_keeps_clean_lines_byte_identical() {
        // Positive control: clean output matched the base implementation byte for byte.
        let line = LogLine {
            timestamp: "2026-10-22T00:00:00Z".into(),
            level: LogLevel::Info,
            target: "thegn::x".into(),
            message: "hello é 界 😀".into(),
            raw: "2026-10-22T00:00:00Z  INFO  thegn::x  hello é 界 😀".into(),
        };
        let obj = serde_json::json!({
            "timestamp": line.timestamp,
            "level": line.level.label(),
            "target": line.target,
            "message": line.message,
        });
        assert_eq!(tail_output(&line, false), line.raw);
        assert_eq!(tail_output(&line, true), obj.to_string());
    }
}
