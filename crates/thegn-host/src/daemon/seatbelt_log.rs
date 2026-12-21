//! Daemon-owned, event-driven owner for the unified Seatbelt denial stream.

use std::collections::{HashSet, VecDeque};
use std::io;
use std::sync::{Arc, Mutex};

use thegn_core::seatbelt_violation::{
    MAX_SEATBELT_LOG_LINE_BYTES, RunTag, SeatbeltViolation, parse_line,
};
use tokio::sync::{mpsc, oneshot};

pub(crate) const MAX_RETAINED_VIOLATIONS: usize = 128;
const CHILD_EVENT_CAPACITY: usize = 256;
const MAX_SEATBELT_STDERR_LINE_BYTES: usize = 4 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Availability {
    #[default]
    Inactive,
    Available,
    Unavailable,
}

#[derive(Debug)]
enum ChildEvent {
    Line(String),
    Unavailable,
    Exited,
    #[cfg(test)]
    Acknowledged(oneshot::Sender<()>),
}

struct ChildProcess {
    events: mpsc::Receiver<ChildEvent>,
    stop: tokio_util::sync::CancellationToken,
}

trait ChildFactory: Send + Sync + 'static {
    fn start(&self, run_suffix: &str) -> io::Result<ChildProcess>;
}

#[derive(Default)]
struct Snapshot {
    availability: Availability,
    violations: VecDeque<SeatbeltViolation>,
}

#[derive(Clone)]
pub(crate) struct SeatbeltLogSupervisor {
    tx: mpsc::Sender<Command>,
    snapshot: Arc<Mutex<Snapshot>>,
}

enum Command {
    Register(RunTag, oneshot::Sender<()>),
    Remove(RunTag, oneshot::Sender<()>),
    Shutdown(oneshot::Sender<()>),
}

impl SeatbeltLogSupervisor {
    pub(crate) fn start() -> Self {
        Self::with_factory(Arc::new(LogChildFactory))
    }

    /// A supervisor with no log child: registrations are dropped. Tests and the
    /// in-process host, which spawns nothing at construction, use it.
    pub(crate) fn inactive() -> Self {
        let (tx, rx) = mpsc::channel(CHILD_EVENT_CAPACITY);
        drop(rx);
        Self {
            tx,
            snapshot: Arc::new(Mutex::new(Snapshot::default())),
        }
    }

    fn with_factory(factory: Arc<dyn ChildFactory>) -> Self {
        let (tx, rx) = mpsc::channel(CHILD_EVENT_CAPACITY);
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        tokio::spawn(run_supervisor(rx, factory, Arc::clone(&snapshot)));
        Self { tx, snapshot }
    }

    #[cfg_attr(not(test), expect(dead_code))]
    pub(crate) async fn register(&self, tag: RunTag) {
        self.send_and_wait(|reply| Command::Register(tag, reply))
            .await;
    }

    #[cfg_attr(not(test), expect(dead_code))]
    pub(crate) async fn remove(&self, tag: RunTag) {
        self.send_and_wait(|reply| Command::Remove(tag, reply))
            .await;
    }

    pub(crate) async fn shutdown(&self) {
        self.send_and_wait(Command::Shutdown).await;
    }

    async fn send_and_wait(&self, command: impl FnOnce(oneshot::Sender<()>) -> Command) {
        let (reply, receive) = oneshot::channel();
        if self.tx.send(command(reply)).await.is_ok() && receive.await.is_err() {
            tracing::trace!("Seatbelt supervisor ended before acknowledging a command");
        }
    }

    #[cfg_attr(not(test), expect(dead_code))]
    pub(crate) fn availability(&self) -> Availability {
        self.snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .availability
    }

    #[cfg_attr(not(test), expect(dead_code))]
    pub(crate) fn violations(&self) -> Vec<SeatbeltViolation> {
        self.snapshot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .violations
            .iter()
            .cloned()
            .collect()
    }
}

async fn run_supervisor(
    mut commands: mpsc::Receiver<Command>,
    factory: Arc<dyn ChildFactory>,
    snapshot: Arc<Mutex<Snapshot>>,
) {
    let mut tags = HashSet::new();
    let mut child: Option<ChildProcess> = None;
    let mut stopping = false;
    let mut stop_replies = Vec::new();
    let mut start_replies = Vec::new();
    let mut permission_denied = false;

    loop {
        tokio::select! {
            command = commands.recv() => {
                match command {
                    Some(Command::Register(tag, reply)) => {
                        let was_empty = tags.is_empty();
                        let run_suffix = run_suffix(&tag);
                        tags.insert(tag);
                        if stopping {
                            start_replies.push(reply);
                        } else if was_empty && child.is_none() && !permission_denied {
                            match factory.start(&run_suffix) {
                                Ok(started) => {
                                    child = Some(started);
                                    set_availability(&snapshot, Availability::Available);
                                }
                                Err(error) => {
                                    permission_denied = error.kind() == io::ErrorKind::PermissionDenied;
                                    set_availability(&snapshot, Availability::Unavailable);
                                    tracing::debug!(%error, "Seatbelt log stream unavailable");
                                }
                            }
                            acknowledge(reply);
                        } else {
                            acknowledge(reply);
                        }
                    }
                    Some(Command::Remove(tag, reply)) => {
                        tags.remove(&tag);
                        if tags.is_empty() {
                            if let Some(active) = child.take() {
                                active.stop.cancel();
                                child = Some(active);
                                stopping = true;
                                stop_replies.push(reply);
                            } else {
                                set_availability(
                                    &snapshot,
                                    if permission_denied {
                                        Availability::Unavailable
                                    } else {
                                        Availability::Inactive
                                    },
                                );
                                acknowledge(reply);
                            }
                        } else {
                            acknowledge(reply);
                        }
                    }
                    Some(Command::Shutdown(reply)) => {
                        tags.clear();
                        if let Some(active) = child.take() {
                            active.stop.cancel();
                            let mut events = active.events;
                            while let Some(event) = events.recv().await {
                                if matches!(event, ChildEvent::Exited) {
                                    break;
                                }
                            }
                        }
                        for pending in stop_replies.drain(..) {
                            acknowledge(pending);
                        }
                        for pending in start_replies.drain(..) {
                            acknowledge(pending);
                        }
                        set_availability(&snapshot, Availability::Inactive);
                        acknowledge(reply);
                        break;
                    }
                    None => {
                        if let Some(active) = child.take() {
                            active.stop.cancel();
                            let mut events = active.events;
                            while let Some(event) = events.recv().await {
                                if matches!(event, ChildEvent::Exited) {
                                    break;
                                }
                            }
                        }
                        break;
                    }
                }
            }
            event = async {
                match child.as_mut() {
                    Some(active) => active.events.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                match event {
                    Some(ChildEvent::Line(line)) => {
                        let known_tags = tags.iter().cloned().collect::<Vec<_>>();
                        if let Some(violation) = parse_line(&line, &known_tags) {
                            let mut state = snapshot
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            if state.violations.len() == MAX_RETAINED_VIOLATIONS {
                                state.violations.pop_front();
                            }
                            state.violations.push_back(violation);
                        }
                    }
                    Some(ChildEvent::Unavailable) => {
                        permission_denied = true;
                        set_availability(&snapshot, Availability::Unavailable);
                    }
                    #[cfg(test)]
                    Some(ChildEvent::Acknowledged(reply)) => acknowledge(reply),
                    Some(ChildEvent::Exited) | None => {
                        child = None;
                        let was_stopping = stopping;
                        stopping = false;
                        for reply in stop_replies.drain(..) {
                            acknowledge(reply);
                        }
                        if tags.is_empty() {
                            set_availability(
                                &snapshot,
                                if permission_denied {
                                    Availability::Unavailable
                                } else {
                                    Availability::Inactive
                                },
                            );
                        } else if was_stopping {
                            if permission_denied {
                                set_availability(&snapshot, Availability::Unavailable);
                            } else {
                                let run_suffix = tags
                                    .iter()
                                    .next()
                                    .map(run_suffix)
                                    .unwrap_or_default();
                                match factory.start(&run_suffix) {
                                    Ok(started) => {
                                        child = Some(started);
                                        set_availability(&snapshot, Availability::Available);
                                    }
                                    Err(error) => {
                                        permission_denied = error.kind()
                                            == io::ErrorKind::PermissionDenied;
                                        set_availability(&snapshot, Availability::Unavailable);
                                    }
                                }
                            }
                        } else {
                            set_availability(&snapshot, Availability::Unavailable);
                        }
                        for reply in start_replies.drain(..) {
                            acknowledge(reply);
                        }
                    }
                }
            }
        }
    }
}

fn set_availability(snapshot: &Mutex<Snapshot>, availability: Availability) {
    snapshot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .availability = availability;
}

fn run_suffix(tag: &RunTag) -> String {
    tag.as_str()
        .rsplit_once('~')
        .map(|(_, suffix)| suffix.to_owned())
        .unwrap_or_default()
}

fn acknowledge(reply: oneshot::Sender<()>) {
    if reply.send(()).is_err() {
        tracing::trace!("Seatbelt supervisor caller stopped waiting");
    }
}

struct LogChildFactory;

const LOG_EXECUTABLE: &str = "/usr/bin/log";

fn log_command_spec(run_suffix: &str) -> Vec<String> {
    let predicate = format!("eventMessage ENDSWITH \"~{run_suffix}\"");
    vec![
        "stream".to_owned(),
        "--style".to_owned(),
        "ndjson".to_owned(),
        "--predicate".to_owned(),
        predicate,
    ]
}

enum BoundedRecord {
    Eof,
    Overlong,
    Bytes(Vec<u8>),
}

fn own_child(
    mut child: tokio::process::Child,
    stop: tokio_util::sync::CancellationToken,
    stdout_reader: tokio::task::JoinHandle<()>,
    stderr_reader: tokio::task::JoinHandle<()>,
    event_tx: mpsc::Sender<ChildEvent>,
) {
    tokio::spawn(async move {
        let child_result = tokio::select! {
            _ = stop.cancelled() => {
                if let Err(error) = child.start_kill() {
                    tracing::debug!(%error, "could not signal Seatbelt log child");
                }
                child.wait().await
            }
            result = child.wait() => result,
        };
        if let Err(error) = child_result {
            tracing::debug!(%error, "could not reap Seatbelt log child");
        }
        stdout_reader.abort();
        stderr_reader.abort();
        drop(stdout_reader.await);
        drop(stderr_reader.await);
        if event_tx.try_send(ChildEvent::Exited).is_err() {
            tracing::debug!("Seatbelt supervisor exited before child notification");
        }
    });
}

async fn read_bounded_record<R>(reader: &mut R, max_bytes: usize) -> io::Result<BoundedRecord>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    use tokio::io::AsyncBufReadExt;

    let mut bytes = Vec::with_capacity(max_bytes.min(1024));
    let mut overlong = false;
    loop {
        let (take, record_done, eof) = {
            let buffer = reader.fill_buf().await?;
            if buffer.is_empty() {
                (0, false, true)
            } else {
                let end = buffer.iter().position(|byte| *byte == b'\n');
                let take = end.map_or(buffer.len(), |index| index + 1);
                let content_len = end.unwrap_or(take);
                if !overlong {
                    let available = max_bytes.saturating_sub(bytes.len());
                    bytes.extend_from_slice(&buffer[..content_len.min(available)]);
                    if content_len > available {
                        overlong = true;
                    }
                }
                (take, end.is_some(), false)
            }
        };
        if eof {
            return if bytes.is_empty() && !overlong {
                Ok(BoundedRecord::Eof)
            } else if overlong {
                Ok(BoundedRecord::Overlong)
            } else {
                Ok(BoundedRecord::Bytes(bytes))
            };
        }
        reader.consume(take);
        if record_done {
            if overlong {
                return Ok(BoundedRecord::Overlong);
            }
            if bytes.last() == Some(&b'\r') {
                bytes.pop();
            }
            return Ok(BoundedRecord::Bytes(bytes));
        }
    }
}

impl ChildFactory for LogChildFactory {
    fn start(&self, run_suffix: &str) -> io::Result<ChildProcess> {
        if !crate::platform::seatbelt_log_supported() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "unified log stream is available only on macOS",
            ));
        }

        let mut command = tokio::process::Command::new(LOG_EXECUTABLE);
        command.args(log_command_spec(run_suffix));
        let mut child = command.spawn()?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("log stream stdout was not piped"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("log stream stderr was not piped"))?;
        let (event_tx, events) = mpsc::channel(CHILD_EVENT_CAPACITY);
        let stop = tokio_util::sync::CancellationToken::new();
        let stdout_events = event_tx.clone();
        let stdout_reader = tokio::spawn(async move {
            use tokio::io::BufReader;
            let mut stdout = BufReader::new(stdout);
            loop {
                match read_bounded_record(&mut stdout, MAX_SEATBELT_LOG_LINE_BYTES).await {
                    Ok(BoundedRecord::Bytes(line)) => {
                        if let Ok(line) = String::from_utf8(line) {
                            match stdout_events.try_send(ChildEvent::Line(line)) {
                                Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                                Err(mpsc::error::TrySendError::Closed(_)) => break,
                            }
                        }
                    }
                    Ok(BoundedRecord::Overlong) => {}
                    Ok(BoundedRecord::Eof) => break,
                    Err(error) => {
                        tracing::debug!(%error, "could not read Seatbelt log child stdout");
                        break;
                    }
                }
            }
        });
        let stderr_events = event_tx.clone();
        let stderr_reader = tokio::spawn(async move {
            use tokio::io::BufReader;
            let mut stderr = BufReader::new(stderr);
            loop {
                match read_bounded_record(&mut stderr, MAX_SEATBELT_STDERR_LINE_BYTES).await {
                    Ok(BoundedRecord::Bytes(line)) => {
                        let line = String::from_utf8_lossy(&line).to_ascii_lowercase();
                        if (line.contains("permission")
                            || line.contains("not authorized")
                            || line.contains("must be admin"))
                            && stderr_events.send(ChildEvent::Unavailable).await.is_err()
                        {
                            break;
                        }
                    }
                    Ok(BoundedRecord::Overlong) => {}
                    Ok(BoundedRecord::Eof) => break,
                    Err(error) => {
                        tracing::debug!(%error, "could not read Seatbelt log child stderr");
                        break;
                    }
                }
            }
        });
        own_child(child, stop.clone(), stdout_reader, stderr_reader, event_tx);
        Ok(ChildProcess { events, stop })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Availability, BoundedRecord, CHILD_EVENT_CAPACITY, ChildEvent, ChildFactory, ChildProcess,
        MAX_RETAINED_VIOLATIONS, MAX_SEATBELT_STDERR_LINE_BYTES, SeatbeltLogSupervisor, own_child,
        read_bounded_record,
    };
    use std::io;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use thegn_core::seatbelt_violation::{DaemonRunId, RunTag, parse_line};
    use tokio::sync::Notify;
    use tokio::sync::mpsc;

    #[derive(Default)]
    struct FakeFactory {
        starts: AtomicUsize,
        stops: Arc<AtomicUsize>,
        child_events: Mutex<Vec<mpsc::Sender<ChildEvent>>>,
        unavailable: bool,
        running_refusal: bool,
        gate_first_exit: bool,
        released: Arc<Notify>,
        stopping: Arc<Notify>,
        active: Arc<AtomicUsize>,
        overlapped: Arc<AtomicBool>,
    }

    impl ChildFactory for FakeFactory {
        fn start(&self, _run_suffix: &str) -> io::Result<ChildProcess> {
            let start_number = self.starts.fetch_add(1, Ordering::SeqCst) + 1;
            if self.active.fetch_add(1, Ordering::SeqCst) > 0 {
                self.overlapped.store(true, Ordering::SeqCst);
            }
            if self.unavailable {
                self.active.fetch_sub(1, Ordering::SeqCst);
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"));
            }
            let (event_tx, events) = mpsc::channel(CHILD_EVENT_CAPACITY);
            let stop = tokio_util::sync::CancellationToken::new();
            let child_stop = stop.clone();
            self.child_events.lock().unwrap().push(event_tx.clone());
            if self.running_refusal {
                event_tx
                    .try_send(ChildEvent::Unavailable)
                    .expect("fake child event receiver remains open");
            }
            let stops = Arc::clone(&self.stops);
            let released = Arc::clone(&self.released);
            let stopping = Arc::clone(&self.stopping);
            let active = Arc::clone(&self.active);
            let gate_exit = self.gate_first_exit && start_number == 1;
            // The fake's supervisor receives the same explicit exit notification
            // as the production child owner after the stop event.
            tokio::spawn(async move {
                child_stop.cancelled().await;
                stopping.notify_one();
                if gate_exit {
                    released.notified().await;
                }
                active.fetch_sub(1, Ordering::SeqCst);
                stops.fetch_add(1, Ordering::SeqCst);
                event_tx
                    .send(ChildEvent::Exited)
                    .await
                    .expect("fake child event receiver remains open");
            });
            Ok(ChildProcess { events, stop })
        }
    }

    fn tag(n: u8) -> RunTag {
        RunTag::new([n; 8], DaemonRunId::new([0xa2; 8]))
    }

    fn supervisor(factory: &Arc<FakeFactory>) -> SeatbeltLogSupervisor {
        let factory: Arc<dyn ChildFactory> = factory.clone();
        SeatbeltLogSupervisor::with_factory(factory)
    }

    #[tokio::test]
    async fn supervisor_stops_with_last_seatbelt_pane() {
        let factory = Arc::new(FakeFactory::default());
        let supervisor = supervisor(&factory);
        let pane_tag = tag(1);
        supervisor.register(pane_tag.clone()).await;
        supervisor.remove(pane_tag).await;
        assert_eq!(factory.starts.load(Ordering::SeqCst), 1);
        assert_eq!(factory.stops.load(Ordering::SeqCst), 1);
        assert_eq!(supervisor.availability(), Availability::Inactive);
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn several_panes_share_one_child() {
        let factory = Arc::new(FakeFactory::default());
        let supervisor = supervisor(&factory);
        let first = tag(1);
        let second = tag(2);
        supervisor.register(first.clone()).await;
        supervisor.register(second.clone()).await;
        supervisor.remove(first).await;
        assert_eq!(factory.starts.load(Ordering::SeqCst), 1);
        assert_eq!(factory.stops.load(Ordering::SeqCst), 0);
        supervisor.remove(second).await;
        assert_eq!(factory.stops.load(Ordering::SeqCst), 1);
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_stops_and_reaps_child() {
        let factory = Arc::new(FakeFactory::default());
        let supervisor = supervisor(&factory);
        supervisor.register(tag(1)).await;
        supervisor.shutdown().await;
        assert_eq!(factory.stops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn unknown_tag_lines_are_ignored() {
        let factory = Arc::new(FakeFactory::default());
        let supervisor = supervisor(&factory);
        let known = tag(1);
        supervisor.register(known.clone()).await;
        let sender = factory.child_events.lock().unwrap()[0].clone();
        let unknown = format!(
            r#"{{"eventMessage":"Sandbox: shell(1) deny(1) file-write-create /tmp/x {}"}}"#,
            tag(2).as_str()
        );
        sender
            .send(ChildEvent::Line(unknown))
            .await
            .expect("fake child event receiver remains open");
        let known_line = format!(
            r#"{{"eventMessage":"Sandbox: shell(2) deny(1) file-write-create /tmp/x {}"}}"#,
            known.as_str()
        );
        sender
            .send(ChildEvent::Line(known_line))
            .await
            .expect("fake child event receiver remains open");
        sync_after_events(&sender).await;
        assert_eq!(supervisor.violations().len(), 1);
        assert_eq!(supervisor.violations()[0].tag, known);
        assert_eq!(supervisor.violations()[0].pid, 2);
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn retained_events_are_bounded() {
        let factory = Arc::new(FakeFactory::default());
        let supervisor = supervisor(&factory);
        let known = tag(1);
        supervisor.register(known.clone()).await;
        let sender = factory.child_events.lock().unwrap()[0].clone();
        let denial = |pid: usize| {
            format!(
                r#"{{"eventMessage":"Sandbox: shell({pid}) deny(1) file-write-create /tmp/x {}"}}"#,
                known.as_str()
            )
        };
        for pid in 0..MAX_RETAINED_VIOLATIONS + 5 {
            sender
                .send(ChildEvent::Line(denial(pid)))
                .await
                .expect("fake child event receiver remains open");
        }
        sync_after_events(&sender).await;
        assert_eq!(supervisor.violations().len(), MAX_RETAINED_VIOLATIONS);
        assert_eq!(supervisor.violations()[0].pid, 5);
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn non_admin_reports_unavailable() {
        let factory = Arc::new(FakeFactory {
            unavailable: true,
            ..FakeFactory::default()
        });
        let supervisor = supervisor(&factory);
        supervisor.register(tag(1)).await;
        assert_eq!(supervisor.availability(), Availability::Unavailable);
        supervisor.remove(tag(1)).await;
        supervisor.register(tag(2)).await;
        assert_eq!(factory.starts.load(Ordering::SeqCst), 1);
        assert_eq!(supervisor.availability(), Availability::Unavailable);
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn registration_waits_for_old_child_reap_before_replacement_start() {
        let factory = Arc::new(FakeFactory {
            gate_first_exit: true,
            ..FakeFactory::default()
        });
        let supervisor = supervisor(&factory);
        let first = tag(1);
        supervisor.register(first.clone()).await;
        let remove_supervisor = supervisor.clone();
        let remove = tokio::spawn(async move { remove_supervisor.remove(first).await });
        factory.stopping.notified().await;
        let register_supervisor = supervisor.clone();
        let register = tokio::spawn(async move { register_supervisor.register(tag(2)).await });
        tokio::task::yield_now().await;
        assert!(!register.is_finished());
        assert_eq!(factory.starts.load(Ordering::SeqCst), 1);
        factory.released.notify_one();
        remove.await.expect("last-tag removal completes after reap");
        register
            .await
            .expect("replacement registration completes after start");
        assert_eq!(factory.starts.load(Ordering::SeqCst), 2);
        assert!(!factory.overlapped.load(Ordering::SeqCst));
        assert_eq!(supervisor.availability(), Availability::Available);
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn post_spawn_permission_refusal_stays_latched_after_tag_removal() {
        let factory = Arc::new(FakeFactory {
            running_refusal: true,
            ..FakeFactory::default()
        });
        let supervisor = supervisor(&factory);
        let first = tag(1);
        supervisor.register(first.clone()).await;
        let sender = factory.child_events.lock().unwrap()[0].clone();
        sync_after_events(&sender).await;
        assert_eq!(supervisor.availability(), Availability::Unavailable);
        supervisor.remove(first).await;
        supervisor.register(tag(2)).await;
        assert_eq!(factory.starts.load(Ordering::SeqCst), 1);
        assert_eq!(supervisor.availability(), Availability::Unavailable);
        supervisor.shutdown().await;
    }

    #[test]
    fn command_uses_trusted_executable_and_run_specific_predicate() {
        assert_eq!(super::LOG_EXECUTABLE, "/usr/bin/log");
        assert_eq!(
            super::log_command_spec("0011223344556677"),
            vec![
                "stream".to_owned(),
                "--style".to_owned(),
                "ndjson".to_owned(),
                "--predicate".to_owned(),
                "eventMessage ENDSWITH \"~0011223344556677\"".to_owned(),
            ]
        );
    }

    async fn sync_after_events(sender: &mpsc::Sender<ChildEvent>) {
        let (reply, receive) = tokio::sync::oneshot::channel();
        sender
            .send(ChildEvent::Acknowledged(reply))
            .await
            .expect("fake child event receiver remains open");
        receive
            .await
            .expect("supervisor acknowledges queued events");
    }

    #[tokio::test]
    async fn oversized_stdout_record_is_discarded_before_next_denial() {
        let known = tag(7);
        let denial = format!(
            r#"{{"eventMessage":"Sandbox: shell(41) deny(1) file-write-create /tmp/x {}"}}"#,
            known.as_str()
        );
        let oversized = vec![b'x'; super::MAX_SEATBELT_LOG_LINE_BYTES + 1];
        let input = [oversized, format!("\n{denial}\n").into_bytes()].concat();
        let mut reader = tokio::io::BufReader::new(std::io::Cursor::new(input));
        assert!(matches!(
            read_bounded_record(&mut reader, super::MAX_SEATBELT_LOG_LINE_BYTES).await,
            Ok(BoundedRecord::Overlong)
        ));
        assert!(matches!(
            read_bounded_record(&mut reader, super::MAX_SEATBELT_LOG_LINE_BYTES).await,
            Ok(BoundedRecord::Bytes(bytes)) if bytes == denial.as_bytes()
        ));
        assert_eq!(parse_line(&denial, &[known]).expect("valid denial").pid, 41);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancellation_reaps_child_after_stdout_closes_early() {
        use std::process::Stdio;
        use std::time::Duration;
        use tokio::io::BufReader;

        let mut child = tokio::process::Command::new("/bin/sh")
            .args(["-c", "exec 1>&-; /bin/sleep 30"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("test child starts");
        let stdout = child.stdout.take().expect("stdout was piped");
        let stderr = child.stderr.take().expect("stderr was piped");
        let (stdout_closed, stdout_closed_rx) = tokio::sync::oneshot::channel();
        let stdout_reader = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            drop(read_bounded_record(&mut reader, super::MAX_SEATBELT_LOG_LINE_BYTES).await);
            assert!(
                stdout_closed.send(()).is_ok(),
                "stdout EOF receiver remains open"
            );
        });
        let stderr_reader = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            while let Ok(BoundedRecord::Bytes(_)) =
                read_bounded_record(&mut reader, MAX_SEATBELT_STDERR_LINE_BYTES).await
            {}
        });
        let (event_tx, mut events) = mpsc::channel(CHILD_EVENT_CAPACITY);
        let stop = tokio_util::sync::CancellationToken::new();
        own_child(child, stop.clone(), stdout_reader, stderr_reader, event_tx);
        tokio::time::timeout(Duration::from_secs(2), stdout_closed_rx)
            .await
            .expect("stdout closes while the child remains alive")
            .expect("stdout reader reports EOF");
        stop.cancel();
        let exit = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("cancellation waits for child reap")
            .expect("child owner reports exit");
        assert!(matches!(exit, ChildEvent::Exited));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn child_exit_is_reported_before_inherited_pipe_eof() {
        use std::process::Stdio;
        use std::time::Duration;
        use tokio::io::{AsyncWriteExt, BufReader};

        let mut child = tokio::process::Command::new("/bin/sh")
            .args(["-c", "/bin/sleep 30 & echo $!; read line"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("test child starts");
        let mut stdin = child.stdin.take().expect("stdin was piped");
        let stdout = child.stdout.take().expect("stdout was piped");
        let stderr = child.stderr.take().expect("stderr was piped");
        let (pid_tx, pid_rx) = tokio::sync::oneshot::channel();
        let stdout_reader = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            if let Ok(BoundedRecord::Bytes(pid)) =
                read_bounded_record(&mut reader, super::MAX_SEATBELT_LOG_LINE_BYTES).await
            {
                drop(pid_tx.send(String::from_utf8_lossy(&pid).into_owned()));
            }
            std::future::pending::<()>().await;
        });
        let stderr_reader = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            while let Ok(BoundedRecord::Bytes(_)) =
                read_bounded_record(&mut reader, MAX_SEATBELT_STDERR_LINE_BYTES).await
            {}
        });
        let (event_tx, mut events) = mpsc::channel(CHILD_EVENT_CAPACITY);
        let stop = tokio_util::sync::CancellationToken::new();
        own_child(child, stop, stdout_reader, stderr_reader, event_tx);
        let pid = tokio::time::timeout(Duration::from_secs(2), pid_rx)
            .await
            .expect("background process pid is emitted")
            .expect("stdout reader returns the background pid");
        stdin
            .write_all(b"exit\n")
            .await
            .expect("release shell child");
        drop(stdin);
        let exit = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("direct child exit is independent of pipe EOF")
            .expect("child owner reports exit");
        assert!(matches!(exit, ChildEvent::Exited));
        drop(
            tokio::process::Command::new("/bin/kill")
                .args(["-TERM", pid.trim()])
                .status()
                .await,
        );
    }

    #[tokio::test]
    async fn oversized_stderr_record_is_discarded_at_its_delimiter() {
        assert_eq!(MAX_SEATBELT_STDERR_LINE_BYTES, 4 * 1024);
        const { assert!(MAX_SEATBELT_STDERR_LINE_BYTES < super::MAX_SEATBELT_LOG_LINE_BYTES) };
        let oversized = vec![b'x'; MAX_SEATBELT_STDERR_LINE_BYTES + 1];
        let input = [oversized, b"\nMust be admin\n".to_vec()].concat();
        let mut reader = tokio::io::BufReader::new(std::io::Cursor::new(input));
        assert!(matches!(
            read_bounded_record(&mut reader, MAX_SEATBELT_STDERR_LINE_BYTES).await,
            Ok(BoundedRecord::Overlong)
        ));
        assert!(matches!(
            read_bounded_record(&mut reader, MAX_SEATBELT_STDERR_LINE_BYTES).await,
            Ok(BoundedRecord::Bytes(bytes)) if bytes == b"Must be admin"
        ));
    }
}
