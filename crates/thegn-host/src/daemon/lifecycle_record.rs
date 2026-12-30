//! The always-on record of why and when each daemon started and exited
//! (THE-4618). `[log]` file output is off by default and a detached daemon's
//! stderr is null, so this small JSON-lines file in the state directory is the
//! only evidence a default install keeps.
//!
//! Every writer appends one line: the daemon (start, exit, and the next start's
//! "vanished" finding) and the client's child waiter (a failed wait status).
//! The file is rotated to one backup at [`CAP_BYTES`], so it stays bounded.

use std::collections::HashSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use thegn_core::store::DaemonRow;

/// Size at which the record file is rotated to its single backup.
// mechanism: rotation size of the always-on evidence file
const CAP_BYTES: u64 = 64 * 1024;
/// Read bound per file: the cap plus room for appends that raced a rotation.
// mechanism: read bound, the cap plus room for appends that raced a rotation
const READ_BYTES: u64 = 4 * CAP_BYTES;

/// Why a daemon exited.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Reason {
    Rpc,
    Idle,
    Sigterm,
    Sigint,
    Error,
}

impl Reason {
    /// The name `platform::register_shutdown_signal` resolves to.
    pub(crate) fn from_signal(name: &str) -> Self {
        if name == "sigint" {
            Self::Sigint
        } else {
            Self::Sigterm
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Rpc => "rpc",
            Self::Idle => "idle",
            Self::Sigterm => "sigterm",
            Self::Sigint => "sigint",
            Self::Error => "error",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Event {
    Start,
    Exit,
    /// A later start found the registry row of a dead process.
    Vanished,
    /// The spawning client's waiter saw a non-zero or signalled status.
    Status,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Record {
    pub event: Event,
    pub at_ms: i64,
    pub pid: i64,
    /// Unknown to the client's waiter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<Reason>,
    /// Live sessions when the daemon began stopping them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uptime_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_heartbeat_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

impl Record {
    fn new(event: Event, at_ms: i64, pid: i64) -> Self {
        Self {
            event,
            at_ms,
            pid,
            daemon_id: None,
            version: None,
            reason: None,
            sessions: None,
            started_at_ms: None,
            uptime_ms: None,
            last_heartbeat_ms: None,
            status: None,
        }
    }

    /// The record for a spawned daemon whose wait status was not success.
    pub(crate) fn wait_status(pid: u32, status: String, at_ms: i64) -> Self {
        Self {
            status: Some(status),
            ..Self::new(Event::Status, at_ms, i64::from(pid))
        }
    }
}

/// What one running daemon has learned about its own exit. The first cause and
/// the first session count win: an RPC stop drains the sessions before teardown
/// drains the (then empty) map again.
#[derive(Default)]
pub(crate) struct ExitNote {
    start: OnceLock<Record>,
    cause: OnceLock<Reason>,
    sessions: OnceLock<usize>,
}

impl ExitNote {
    /// Remember this daemon's identity and return its start record.
    pub(crate) fn start(
        &self,
        daemon_id: &str,
        pid: i64,
        version: &str,
        started_at_ms: i64,
    ) -> Record {
        let record = Record {
            daemon_id: Some(daemon_id.to_string()),
            version: Some(version.to_string()),
            started_at_ms: Some(started_at_ms),
            ..Record::new(Event::Start, started_at_ms, pid)
        };
        self.start.get_or_init(|| record).clone()
    }

    pub(crate) fn cause(&self, reason: Reason) {
        // First cause wins; a later one is a consequence of the shutdown.
        self.cause.get_or_init(|| reason);
    }

    pub(crate) fn sessions(&self, live: usize) {
        self.sessions.get_or_init(|| live);
    }

    /// The exit record, or `None` for a service that never recorded a start
    /// (the in-process host). No noted cause means the daemon body failed.
    pub(crate) fn exit(&self, at_ms: i64) -> Option<Record> {
        let start = self.start.get()?;
        Some(Record {
            event: Event::Exit,
            at_ms,
            reason: Some(self.cause.get().copied().unwrap_or(Reason::Error)),
            sessions: Some(self.sessions.get().copied().unwrap_or(0)),
            uptime_ms: start
                .started_at_ms
                .map(|started| at_ms.saturating_sub(started).max(0)),
            ..start.clone()
        })
    }
}

/// The record file of this state directory.
pub(crate) fn path() -> PathBuf {
    thegn_core::util::xdg_state_home()
        .join("thegn")
        .join("daemon-lifecycle.jsonl")
}

fn backup(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".1");
    PathBuf::from(name)
}

/// Append to this state directory's record file. A failure is logged (which
/// reaches nothing unless a log sink is configured) and otherwise ignored: the
/// record is evidence, never a reason to keep a daemon from starting or exiting.
pub(crate) fn append(record: &Record) {
    if let Err(error) = append_to(&path(), record) {
        tracing::warn!(target: "thegn::daemon", %error, "could not write the daemon lifecycle record");
    }
}

fn over_cap(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.len() > CAP_BYTES)
}

fn append_to(path: &Path, record: &Record) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if over_cap(path) {
        thegn_core::fsperm::rotate_log_if_over(path, CAP_BYTES)?;
        // The pinned-directory rotation is a no-op off Unix.
        if over_cap(path) {
            thegn_core::fsperm::rename_replace(path, &backup(path))?;
        }
    }
    let mut line = serde_json::to_vec(record)?;
    line.push(b'\n');
    thegn_core::fsperm::open_log_append(path)?.write_all(&line)
}

/// Every retained record of this state directory, oldest first.
pub(crate) fn read() -> Vec<Record> {
    read_from(&path())
}

/// Reads only; a missing file or a torn line contributes nothing.
fn read_from(path: &Path) -> Vec<Record> {
    let mut records = Vec::new();
    for file in [backup(path), path.to_path_buf()] {
        let Ok(text) = thegn_core::fsperm::read_regular_text_bounded(&file, READ_BYTES) else {
            continue;
        };
        records.extend(
            text.lines()
                .filter_map(|line| serde_json::from_str::<Record>(line).ok()),
        );
    }
    records
}

/// Record each dead registry row that has neither an exit nor a vanished
/// record yet, oldest heartbeat first, so the newest is the last exit.
pub(crate) fn record_vanished(rows: &[DaemonRow], at_ms: i64) {
    record_vanished_to(&path(), rows, at_ms);
}

fn record_vanished_to(path: &Path, rows: &[DaemonRow], at_ms: i64) {
    if rows.is_empty() {
        return;
    }
    let mut known: HashSet<String> = read_from(path)
        .into_iter()
        .filter(|r| matches!(r.event, Event::Exit | Event::Vanished))
        .filter_map(|r| r.daemon_id)
        .collect();
    let mut rows: Vec<&DaemonRow> = rows.iter().collect();
    rows.sort_by_key(|row| row.heartbeat_at);
    for row in rows {
        if !known.insert(row.daemon_id.clone()) {
            continue;
        }
        tracing::warn!(
            target: "thegn::daemon",
            "previous daemon {} vanished without teardown, last heartbeat {}",
            row.daemon_id,
            utc(row.heartbeat_at)
        );
        let record = Record {
            daemon_id: Some(row.daemon_id.clone()),
            version: Some(row.version.clone()),
            started_at_ms: Some(row.started_at),
            uptime_ms: Some(row.heartbeat_at.saturating_sub(row.started_at).max(0)),
            last_heartbeat_ms: Some(row.heartbeat_at),
            ..Record::new(Event::Vanished, at_ms, row.pid)
        };
        if let Err(error) = append_to(path, &record) {
            tracing::warn!(target: "thegn::daemon", %error, "could not write the daemon lifecycle record");
        }
    }
}

/// The most recent exit: a teardown or vanished record, joined with the wait
/// status of the same process when a client saw one.
pub(crate) fn last_exit(records: &[Record]) -> Option<Record> {
    let newest = records.iter().rev().find(|r| r.event != Event::Start)?;
    let same_process = |exit: &Record, status: &Record| {
        exit.pid == status.pid && exit.started_at_ms.is_some_and(|at| status.at_ms >= at)
    };
    let exit = if newest.event == Event::Status {
        records
            .iter()
            .rev()
            .find(|r| matches!(r.event, Event::Exit | Event::Vanished) && same_process(r, newest))
    } else {
        Some(newest)
    };
    let Some(exit) = exit else {
        return Some(newest.clone());
    };
    let status = records
        .iter()
        .rev()
        .find(|r| r.event == Event::Status && same_process(exit, r))
        .and_then(|r| r.status.clone());
    Some(Record {
        status,
        ..exit.clone()
    })
}

fn utc(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|at| at.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_else(|| format!("{ms} ms"))
}

/// One line for `thegn doctor`.
pub(crate) fn describe(record: &Record) -> String {
    let id = record.daemon_id.as_deref().unwrap_or("unknown");
    let age = |ms: i64| thegn_core::util::age_secs(ms / 1000);
    let mut line = match record.event {
        Event::Vanished => format!(
            "daemon {id} (pid {}) vanished without teardown, last heartbeat {}",
            record.pid,
            utc(record.last_heartbeat_ms.unwrap_or(record.at_ms))
        ),
        Event::Exit => format!(
            "daemon {id} (pid {}) exited at {}: reason {}, {} live session(s)",
            record.pid,
            utc(record.at_ms),
            record.reason.map_or("unknown", Reason::as_str),
            record.sessions.unwrap_or(0)
        ),
        Event::Start | Event::Status => format!(
            "spawned daemon (pid {}) exited at {} without a teardown record",
            record.pid,
            utc(record.at_ms)
        ),
    };
    if let Some(uptime) = record.uptime_ms {
        line.push_str(&format!(", up {}", age(uptime)));
    }
    if let Some(version) = record.version.as_deref() {
        line.push_str(&format!(", version {version}"));
    }
    if let Some(status) = record.status.as_deref() {
        line.push_str(&format!(", wait {status}"));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, pid: i64) -> DaemonRow {
        DaemonRow {
            daemon_id: id.into(),
            pid,
            scope: "v1-scope-a".into(),
            endpoint: "/run/example/control.sock".into(),
            tcp_addr: None,
            control_origin: None,
            hostname: "build-host-1".into(),
            version: "test".into(),
            started_at: 1_000,
            heartbeat_at: 5_000,
        }
    }

    #[test]
    fn exit_keeps_the_first_cause_and_session_count() {
        for (noted, expected) in [
            (Some(Reason::Rpc), Reason::Rpc),
            (Some(Reason::Idle), Reason::Idle),
            (Some(Reason::Sigterm), Reason::Sigterm),
            (Some(Reason::Sigint), Reason::Sigint),
            (None, Reason::Error),
        ] {
            let note = ExitNote::default();
            assert!(note.exit(9_000).is_none(), "no start, no exit record");
            note.start("d1", 7, "test", 1_000);
            if let Some(reason) = noted {
                note.cause(reason);
                note.cause(Reason::Error);
            }
            note.sessions(3);
            note.sessions(0);

            let exit = note.exit(9_000).expect("exit record");
            assert_eq!(exit.reason, Some(expected));
            assert_eq!(exit.sessions, Some(3));
            assert_eq!(exit.uptime_ms, Some(8_000));
            assert_eq!(exit.daemon_id.as_deref(), Some("d1"));
        }
    }

    #[test]
    fn a_dead_row_is_recorded_as_vanished_once_unless_it_tore_down() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("life.jsonl");
        let note = ExitNote::default();
        note.start("clean", 8, "test", 1_000);
        append_to(&file, &note.exit(2_000).expect("exit")).expect("append");

        let rows = [row("killed", 7), row("clean", 8)];
        record_vanished_to(&file, &rows, 9_000);
        record_vanished_to(&file, &rows, 9_500);

        let records = read_from(&file);
        assert_eq!(records.len(), 2);
        let last = last_exit(&records).expect("last exit");
        assert_eq!(last.event, Event::Vanished);
        assert_eq!(last.daemon_id.as_deref(), Some("killed"));
        assert_eq!(last.last_heartbeat_ms, Some(5_000));
        assert!(describe(&last).contains("vanished without teardown"));
    }

    #[test]
    fn the_newest_of_several_vanished_daemons_is_the_last_exit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("life.jsonl");
        let newer = DaemonRow {
            heartbeat_at: 8_000,
            ..row("newer", 7)
        };

        // The registry lists rows newest heartbeat first.
        record_vanished_to(&file, &[newer, row("older", 8)], 9_000);

        let last = last_exit(&read_from(&file)).expect("last exit");
        assert_eq!(last.daemon_id.as_deref(), Some("newer"));
    }

    #[test]
    fn last_exit_joins_the_wait_status_of_the_same_process() {
        let note = ExitNote::default();
        note.start("d1", 7, "test", 1_000);
        let exit = note.exit(2_000).expect("exit");
        let status = Record::wait_status(7, "exit status: 1".into(), 2_100);

        for records in [[exit.clone(), status.clone()], [status.clone(), exit]] {
            let last = last_exit(&records).expect("last exit");
            assert_eq!(last.event, Event::Exit);
            assert_eq!(last.status.as_deref(), Some("exit status: 1"));
        }
        assert_eq!(
            last_exit(std::slice::from_ref(&status)),
            Some(status.clone())
        );
    }

    #[test]
    fn the_record_file_stays_bounded_and_skips_torn_lines() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("life.jsonl");
        std::fs::write(&file, "{torn\n").expect("seed");
        let record = Record::wait_status(7, "x".repeat(1024), 1);
        for _ in 0..200 {
            append_to(&file, &record).expect("append");
        }

        for part in [file.clone(), backup(&file)] {
            let len = std::fs::metadata(&part).expect("metadata").len();
            assert!(len <= CAP_BYTES + 2048, "{len} bytes");
        }
        assert!(read_from(&file).iter().all(|r| *r == record));
    }
}
