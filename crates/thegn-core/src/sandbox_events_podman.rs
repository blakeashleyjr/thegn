//! The podman transport of the sandbox seam's container-events op (THE-79).
//!
//! The only file in the change that names the vendor binary: the `podman
//! events` argv, the vendor JSON mapping, and the PATH probe all live here
//! behind the [`ContainerEvents`] seam (`sandbox_events.rs`). A future
//! docker/Apple events adapter is a sibling file plus a profile-table flip —
//! no other site ever names a container runtime (the `runtime-leak` ratchet).
//!
//! Rootless Podman may also leave its `pause` process after an isolated
//! `XDG_RUNTIME_DIR` is removed. That process belongs to Podman's rootless
//! user namespace and can outlive every client by design; thegn owns and
//! reaps its own `events` clients, but cannot safely stop that namespace.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

use crate::db::Db;
use crate::sandbox::Backend;
use crate::sandbox_events::{
    ContainerEventSink, ContainerEvents, EventKind, RawEvent, persist_opening, register_event_child,
};

struct PodmanEvents {
    /// `backend_prefix(backend)`: plain `["podman"]`, or
    /// `["sudo", "-n", "podman"]` for rootful — so rootful containers' events
    /// stream through the same code (design §2.6 delta 1).
    prefix: Vec<String>,
}

/// Build the podman events transport for `backend`.
pub fn transport(backend: Backend) -> Box<dyn ContainerEvents> {
    Box::new(PodmanEvents {
        prefix: crate::sandbox::backend_prefix(backend),
    })
}

/// The `podman events` argv for `kind`. Network events omit container labels,
/// so their ownership is checked after parsing by `persist`.
fn events_argv(kind: EventKind) -> &'static [&'static str] {
    match kind {
        EventKind::Exec => &[
            "events",
            "--format",
            "json",
            "--filter",
            crate::sandbox_manage::OWNED_LABEL_FILTER,
            "--filter",
            "event=exec",
            "--filter",
            "event=exec_died",
        ],
        EventKind::Network => &[
            "events",
            "--format",
            "json",
            "--filter",
            "type=network",
            "--filter",
            "event=connect",
            "--filter",
            "event=disconnect",
        ],
    }
}

impl ContainerEvents for PodmanEvents {
    fn id(&self) -> &'static str {
        "podman"
    }

    /// The old `have("podman")`, relocated into the impl file: probe the
    /// transport's runtime binary (the last prefix element, after a possible
    /// `sudo`).
    fn available(&self) -> bool {
        match self.prefix.last() {
            Some(bin) => crate::util::have(bin),
            None => false,
        }
    }

    // off-loop: runs on the events-stream thread the host spawned; the
    // blocking read + reap on EOF is exactly the point (audit run.rs:825).
    fn subscribe(self: Box<Self>, kind: EventKind, sink: &mut dyn ContainerEventSink) {
        let prefix = &self.prefix;
        let Some(program) = prefix.first() else {
            return;
        };
        let mut command = Command::new(program);
        command
            .args(&prefix[1..])
            .args(events_argv(kind))
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        crate::sandbox::proc::configure_event_process_group(&mut command);
        let Ok(mut child) = command.spawn() else {
            return;
        };
        let Some(stdout) = child.stdout.take() else {
            drop(register_event_child(child));
            return;
        };
        // Account this watcher's footprint to thegn for as long as it runs.
        let _proc = crate::proc_registry::register(
            crate::proc_registry::GROUP_WATCHER,
            "podman events",
            child.id(),
        );
        let child_guard = register_event_child(child);
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            let Some(ev) = parse_podman_event(&line, kind) else {
                continue;
            };
            // Per-event open stays off the event loop; holding a DB handle for
            // the stream lifetime is deferred separately. Foreign containers
            // (the unfiltered network stream) are dropped before the open.
            if persist_opening(&ev, || Db::open().ok()) > 0 {
                sink.on_batch(1);
            }
        }
        // Drop kills the complete group and reaps on EOF. The process-wide
        // registry also uses this guard at host shutdown.
        drop(child_guard);
    }
}

/// Parse a single JSON line from `podman events` into a vendor-agnostic
/// [`RawEvent`] — the Podman `Name`, `Status`, `Attributes`, `network`, and
/// time-field mapping. Garbage lines → `None`; the thegn-owned name filter
/// lives in `persist`.
fn parse_podman_event(json: &str, kind: EventKind) -> Option<RawEvent> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let container = v["Name"].as_str()?.to_string();
    // Older podman writes an uppercase `TimeNano`; `event_time` covers the
    // lowercase Docker-compatible fields and `Time` in both encodings.
    let ts = event_time(&v)
        .or_else(|| {
            v["TimeNano"]
                .as_i64()
                .map(|nanos| nanos / 1_000_000_000)
                .filter(|&n| n > 0)
        })
        .unwrap_or_else(crate::util::now);
    let (kind, detail) = match kind {
        EventKind::Exec => (
            // The exec-start producer supplies labels alone. The exec-exit
            // producer first embeds execID in Details, then replaces Details
            // with container labels. Both therefore omit the ID from JSON.
            // Preserve None rather than inventing a session identifier.
            v["Status"].as_str().unwrap_or("exec").to_string(),
            v["Attributes"]["execID"].as_str().map(|s| s.to_string()),
        ),
        EventKind::Network => (
            "network".to_string(),
            v["network"].as_str().map(|s| s.to_string()),
        ),
    };
    Some(RawEvent {
        container,
        kind,
        detail,
        ts,
    })
}

/// The event's unix time in seconds. Podman 5 writes the Docker-compatible
/// lowercase `time` integer (plus `timeNano`); older releases write `Time`,
/// as an integer or an RFC 3339 string. A row stamped `0` would be deleted by
/// the next prune pass, so an unreadable time is `None` and the caller stamps
/// the receive time instead.
fn event_time(v: &serde_json::Value) -> Option<i64> {
    let positive = |n: i64| (n > 0).then_some(n);
    if let Some(n) = v["time"].as_i64().and_then(positive) {
        return Some(n);
    }
    if let Some(seconds) = v["timeNano"]
        .as_i64()
        .map(|n| n / 1_000_000_000)
        .and_then(positive)
    {
        return Some(seconds);
    }
    match &v["Time"] {
        serde_json::Value::Number(n) => n.as_i64().and_then(positive),
        serde_json::Value::String(s) => chrono::DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|t| t.timestamp())
            .and_then(positive),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command as StdCommand, Stdio as StdStdio};
    use std::sync::{Mutex, PoisonError};
    use std::time::{Duration, Instant};
    use std::{fs, thread};

    static CHILD_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn fake_long_lived_child() -> Child {
        let mut command = if cfg!(windows) {
            let mut command = StdCommand::new("cmd");
            command.args(["/C", "ping -n 600 127.0.0.1 >NUL"]);
            command
        } else {
            let mut command = StdCommand::new("sleep");
            command.arg("600");
            command
        };
        command.stdout(StdStdio::null()).stderr(StdStdio::null());
        crate::sandbox::proc::configure_event_process_group(&mut command);
        command.spawn().unwrap()
    }

    #[test]
    fn dropping_event_child_guard_kills_and_reaps_child() {
        let _lock = CHILD_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let guard = register_event_child(fake_long_lived_child());
        let reaped = guard.reap_observer();
        drop(guard);
        assert!(reaped.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn subscribe_registers_and_reaps_its_process_group_on_shutdown() {
        let _lock = CHILD_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let temp = tempfile::tempdir().unwrap();
        crate::fsperm::ensure_private_dir(temp.path()).unwrap();
        let pid_path = temp.path().join("events.pid");
        let pid_temp_path = temp.path().join("events.pid.tmp");
        let pid_path_text = pid_path.display().to_string();
        let pid_temp_path_text = pid_temp_path.display().to_string();
        let prefix = if cfg!(windows) {
            vec![
                "powershell".to_owned(),
                "-NoProfile".to_owned(),
                "-Command".to_owned(),
                format!(
                    "$PID | Set-Content -NoNewline '{pid_temp_path_text}'; \
                     Move-Item -Force '{pid_temp_path_text}' '{pid_path_text}'; \
                     Start-Sleep -Seconds 600"
                ),
            ]
        } else {
            vec![
                "sh".to_owned(),
                "-c".to_owned(),
                format!(
                    "echo $$ > '{pid_temp_path_text}' && \
                     mv '{pid_temp_path_text}' '{pid_path_text}' && exec sleep 600"
                ),
            ]
        };
        let subscriber = Box::new(PodmanEvents { prefix });
        let subscriber_thread = crate::thread_name::spawn_named("thegn-ev-test", move || {
            let mut sink = NoopSink;
            subscriber.subscribe(EventKind::Exec, &mut sink);
        });
        let start = Instant::now();
        while !pid_path.exists() && start.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(10));
        }
        let pid_text = match fs::read_to_string(&pid_path) {
            Ok(pid_text) => pid_text,
            Err(error) => {
                crate::sandbox_events::shutdown_event_streams(
                    Instant::now() + Duration::from_secs(2),
                );
                subscriber_thread.join().unwrap();
                panic!("fake events process did not write its pid: {error}");
            }
        };
        let pid = pid_text.trim().parse::<u32>().unwrap();
        let registered_by = Instant::now() + Duration::from_secs(5);
        while !crate::sandbox_events::registered_event_child_pids().contains(&pid)
            && Instant::now() < registered_by
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            crate::sandbox_events::registered_event_child_pids().contains(&pid),
            "subscriber child was not registered before shutdown"
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        crate::sandbox_events::shutdown_event_streams(deadline);
        while !subscriber_thread.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            subscriber_thread.is_finished(),
            "subscriber did not return after EOF"
        );
        subscriber_thread.join().unwrap();
        assert!(Instant::now() < deadline);
        assert!(
            !process_is_alive(pid),
            "subscribe left its events process alive"
        );
    }

    #[test]
    fn shutdown_does_not_wait_past_deadline_when_group_kill_fails() {
        let _lock = CHILD_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut command = if cfg!(windows) {
            let mut command = StdCommand::new("cmd");
            command.args(["/C", "ping -n 3 127.0.0.1 >NUL"]);
            command
        } else {
            let mut command = StdCommand::new("sleep");
            command.arg("1");
            command
        };
        command.stdout(StdStdio::null()).stderr(StdStdio::null());
        let guard = register_event_child(command.spawn().unwrap());
        let deadline = Instant::now() + Duration::from_millis(30);
        let start = Instant::now();
        crate::sandbox_events::shutdown_event_streams(deadline);
        assert!(start.elapsed() < Duration::from_millis(500));
        drop(guard);
    }

    struct NoopSink;

    impl ContainerEventSink for NoopSink {
        fn on_batch(&mut self, _count: usize) {}
    }

    fn process_is_alive(pid: u32) -> bool {
        if cfg!(windows) {
            let filter = format!("PID eq {pid}");
            StdCommand::new("tasklist")
                .args(["/FI", filter.as_str(), "/NH"])
                .output()
                .map(|output| String::from_utf8_lossy(&output.stdout).contains(&pid.to_string()))
                .unwrap_or(true)
        } else {
            let pid_text = pid.to_string();
            StdCommand::new("kill")
                .args(["-0", pid_text.as_str()])
                .status()
                .map(|status| status.success())
                .unwrap_or(true)
        }
    }

    #[test]
    fn shutdown_kills_and_reaps_each_registered_child_by_deadline() {
        let _lock = CHILD_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let first = register_event_child(fake_long_lived_child());
        let second = register_event_child(fake_long_lived_child());
        let deadline = Instant::now() + Duration::from_secs(2);
        crate::sandbox_events::shutdown_event_streams(deadline);
        assert!(Instant::now() < deadline);
        assert!(first.is_reaped());
        assert!(second.is_reaped());
    }

    #[test]
    fn parse_exec_event_from_podman_json_has_no_exec_id() {
        let line = r#"{"Name":"thegn-wt-feat","Status":"exec","Attributes":{"thegn.managed":"true"},"Time":1700000000,"TimeNano":1700000000000000000,"Type":"container"}"#;
        let ev = parse_podman_event(line, EventKind::Exec).unwrap();
        assert_eq!(ev.container, "thegn-wt-feat");
        assert_eq!(ev.kind, "exec");
        assert_eq!(ev.detail, None);
        assert_eq!(ev.ts, 1700000000);
    }

    #[test]
    fn parse_exec_died_event_keeps_status_without_exec_id() {
        let line = r#"{"Name":"thegn-wt-feat","Status":"exec_died","Attributes":{"thegn.managed":"true"},"Time":1700000001,"Type":"container"}"#;
        let ev = parse_podman_event(line, EventKind::Exec).unwrap();
        assert_eq!(ev.kind, "exec_died");
        assert_eq!(ev.detail, None);
        assert_eq!(ev.ts, 1700000001);
    }

    #[test]
    fn exec_subscription_filters_exec_and_exec_died() {
        let args = events_argv(EventKind::Exec);
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "--filter" && pair[1] == "event=exec")
        );
        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "--filter" && pair[1] == "event=exec_died")
        );
        assert!(
            !args
                .windows(2)
                .any(|pair| pair[0] == "--filter" && pair[1] == "event=die")
        );
    }

    #[test]
    fn parse_network_event() {
        let line = r#"{
            "Name":"thegn-wt-feat",
            "Status":"connect",
            "network":"tcp",
            "Type":"network",
            "Time":1700000002
        }"#;
        let ev = parse_podman_event(line, EventKind::Network).unwrap();
        assert_eq!(ev.kind, "network");
        assert_eq!(ev.detail.as_deref(), Some("tcp"));
        assert_eq!(ev.ts, 1700000002);
    }

    #[test]
    fn subsecond_time_nano_falls_back_to_legacy_time_or_receive_time() {
        let line = r#"{
            "Name":"thegn-wt-feat",
            "Status":"connect",
            "timeNano":999999999,
            "Time":"2023-11-14T22:13:26Z"
        }"#;
        assert_eq!(
            parse_podman_event(line, EventKind::Network).unwrap().ts,
            1700000006
        );

        let before = crate::util::now();
        let line = r#"{
            "Name":"thegn-wt-feat",
            "Status":"connect",
            "timeNano":999999999
        }"#;
        assert!(parse_podman_event(line, EventKind::Network).unwrap().ts >= before);
    }

    #[test]
    fn parse_reads_every_podman_time_spelling_and_never_stamps_zero() {
        // Podman 5: Docker-compatible lowercase `time` + `timeNano`.
        let line = r#"{"Name":"thegn-wt-feat","Status":"exec","time":1700000003,"timeNano":1700000003123456789,"Type":"container"}"#;
        assert_eq!(
            parse_podman_event(line, EventKind::Exec).unwrap().ts,
            1700000003
        );
        let line = r#"{"Name":"thegn-wt-feat","Status":"exec","timeNano":1700000004123456789}"#;
        assert_eq!(
            parse_podman_event(line, EventKind::Exec).unwrap().ts,
            1700000004
        );
        // Podman 4: `Time` as an RFC 3339 string.
        let line =
            r#"{"Name":"thegn-wt-feat","Status":"die","Time":"2023-11-14T22:13:25.5+00:00"}"#;
        assert_eq!(
            parse_podman_event(line, EventKind::Exec).unwrap().ts,
            1700000005
        );
        // No readable time: the receive time, never 0 (which the 7-day prune
        // in `persist` would delete on the next exec event).
        let before = crate::util::now();
        let line = r#"{"Name":"thegn-wt-feat","Status":"exec","Time":"garbage"}"#;
        assert!(parse_podman_event(line, EventKind::Exec).unwrap().ts >= before);
        let line = r#"{"Name":"thegn-wt-feat","Status":"exec"}"#;
        assert!(parse_podman_event(line, EventKind::Exec).unwrap().ts >= before);
    }

    #[test]
    fn garbage_lines_yield_none() {
        assert!(parse_podman_event("not json", EventKind::Exec).is_none());
        // Valid JSON, but not an event object / no container name.
        assert!(parse_podman_event("[1,2,3]", EventKind::Exec).is_none());
        assert!(parse_podman_event(r#"{"Status":"exec"}"#, EventKind::Exec).is_none());
        assert!(parse_podman_event(r#"{"Name":42}"#, EventKind::Network).is_none());
    }

    #[test]
    fn argv_matches_the_moved_filters() {
        assert_eq!(
            events_argv(EventKind::Exec),
            [
                "events",
                "--format",
                "json",
                "--filter",
                crate::sandbox_manage::OWNED_LABEL_FILTER,
                "--filter",
                "event=exec",
                "--filter",
                "event=exec_died",
            ]
        );
        assert_eq!(
            events_argv(EventKind::Network),
            [
                "events",
                "--format",
                "json",
                "--filter",
                "type=network",
                "--filter",
                "event=connect",
                "--filter",
                "event=disconnect",
            ]
        );
    }

    #[test]
    fn create_label_and_events_filter_agree() {
        assert_eq!(
            crate::sandbox_manage::OWNED_LABEL_FILTER,
            format!("label={}", crate::sandbox_manage::OWNED_LABEL)
        );
        assert!(events_argv(EventKind::Exec).contains(&crate::sandbox_manage::OWNED_LABEL_FILTER));
        assert!(
            !events_argv(EventKind::Network).contains(&crate::sandbox_manage::OWNED_LABEL_FILTER)
        );
        assert!(events_argv(EventKind::Network).contains(&"type=network"));
    }
}
