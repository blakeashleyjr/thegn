//! Daemon-owned, event-driven owner for the unified Seatbelt denial stream.

use std::collections::{HashSet, VecDeque};
use std::io;
use std::sync::{Arc, Mutex};

use thegn_core::seatbelt_violation::{RunTag, SeatbeltViolation, parse_line};
use tokio::sync::{mpsc, oneshot};

pub(crate) const MAX_RETAINED_VIOLATIONS: usize = 128;
const CHILD_EVENT_CAPACITY: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Availability {
    Inactive,
    Available,
    Unavailable,
}

impl Default for Availability {
    fn default() -> Self {
        Self::Inactive
    }
}

#[derive(Debug)]
enum ChildEvent {
    Line(String),
    Unavailable,
    Exited,
}

struct ChildProcess {
    events: mpsc::Receiver<ChildEvent>,
    stop: tokio_util::sync::CancellationToken,
}

trait ChildFactory: Send + Sync + 'static {
    fn start(&self) -> io::Result<ChildProcess>;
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

    #[cfg(test)]
    pub(crate) fn inactive() -> Self {
        let (tx, rx) = mpsc::channel(CHILD_EVENT_CAPACITY);
        drop(rx);
        Self {
            tx,
            snapshot: Arc::new(Mutex::new(Snapshot::default())),
        }
    }

    #[cfg(test)]
    fn with_factory(factory: Arc<dyn ChildFactory>) -> Self {
        let (tx, rx) = mpsc::channel(CHILD_EVENT_CAPACITY);
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        tokio::spawn(run_supervisor(rx, factory, Arc::clone(&snapshot)));
        Self { tx, snapshot }
    }

    #[cfg_attr(not(test), expect(dead_code))]
    pub(crate) async fn register(&self, tag: RunTag) {
        self.send_and_wait(|reply| Command::Register(tag, reply)).await;
    }

    #[cfg_attr(not(test), expect(dead_code))]
    pub(crate) async fn remove(&self, tag: RunTag) {
        self.send_and_wait(|reply| Command::Remove(tag, reply)).await;
    }

    pub(crate) async fn shutdown(&self) {
        self.send_and_wait(Command::Shutdown).await;
    }

    async fn send_and_wait(&self, command: impl FnOnce(oneshot::Sender<()>) -> Command) {
        let (reply, receive) = oneshot::channel();
        if self.tx.send(command(reply)).await.is_ok() {
            if receive.await.is_err() {
                tracing::trace!("Seatbelt supervisor ended before acknowledging a command");
            }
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

    loop {
        tokio::select! {
            command = commands.recv() => {
                match command {
                    Some(Command::Register(tag, reply)) => {
                        let was_empty = tags.is_empty();
                        tags.insert(tag);
                        if was_empty && child.is_none() && !stopping {
                            match factory.start() {
                                Ok(started) => {
                                    child = Some(started);
                                    set_availability(&snapshot, Availability::Available);
                                }
                                Err(error) => {
                                    set_availability(&snapshot, Availability::Unavailable);
                                    tracing::debug!(%error, "Seatbelt log stream unavailable");
                                }
                            }
                        }
                        acknowledge(reply);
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
                                set_availability(&snapshot, Availability::Inactive);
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
                        set_availability(&snapshot, Availability::Unavailable);
                    }
                    Some(ChildEvent::Exited) | None => {
                        child = None;
                        let was_stopping = stopping;
                        stopping = false;
                        for reply in stop_replies.drain(..) {
                            acknowledge(reply);
                        }
                        if tags.is_empty() {
                            set_availability(&snapshot, Availability::Inactive);
                        } else if was_stopping {
                            match factory.start() {
                                Ok(started) => {
                                    child = Some(started);
                                    set_availability(&snapshot, Availability::Available);
                                }
                                Err(_) => set_availability(&snapshot, Availability::Unavailable),
                            }
                        } else {
                            set_availability(&snapshot, Availability::Unavailable);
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

fn acknowledge(reply: oneshot::Sender<()>) {
    if reply.send(()).is_err() {
        tracing::trace!("Seatbelt supervisor caller stopped waiting");
    }
}

struct LogChildFactory;

impl ChildFactory for LogChildFactory {
    fn start(&self) -> io::Result<ChildProcess> {
        if !cfg!(target_os = "macos") {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "unified log stream is available only on macOS",
            ));
        }

        let mut command = tokio::process::Command::new("log");
        command
            .args([
                "stream",
                "--style",
                "ndjson",
                "--predicate",
                "eventMessage CONTAINS \"thegn:\"",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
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
        let child_stop = stop.clone();
        let stderr_events = event_tx.clone();
        let stderr_reader = tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, BufReader};
            let mut stderr = BufReader::new(stderr).lines();
            let mut unavailable = false;
            loop {
                match stderr.next_line().await {
                    Ok(Some(line))
                        if line.to_ascii_lowercase().contains("permission")
                            || line.to_ascii_lowercase().contains("not authorized") =>
                    {
                        unavailable = true;
                        if stderr_events
                            .send(ChildEvent::Unavailable)
                            .await
                            .is_err()
                        {
                            return unavailable;
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(error) => {
                        tracing::debug!(%error, "could not read Seatbelt log child stderr");
                        break;
                    }
                }
            }
            unavailable
        });
        tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, BufReader};
            let mut stdout = BufReader::new(stdout).lines();
            loop {
                tokio::select! {
                    line = stdout.next_line() => match line {
                        Ok(Some(line)) => {
                            if event_tx.send(ChildEvent::Line(line)).await.is_err() {
                                break;
                            }
                        }
                        Ok(None) | Err(_) => break,
                    },
                    _ = child_stop.cancelled() => {
                        if let Err(error) = child.start_kill() {
                            tracing::debug!(%error, "could not signal Seatbelt log child");
                        }
                        break;
                    }
                }
            }
            if let Err(error) = child.wait().await {
                tracing::debug!(%error, "could not reap Seatbelt log child");
            }
            let unavailable = match stderr_reader.await {
                Ok(unavailable) => unavailable,
                Err(error) => {
                    tracing::debug!(%error, "Seatbelt log stderr reader stopped unexpectedly");
                    false
                }
            };
            if unavailable {
                if event_tx.send(ChildEvent::Unavailable).await.is_err() {
                    return;
                }
            }
            if event_tx.send(ChildEvent::Exited).await.is_err() {
                tracing::debug!("Seatbelt supervisor exited before child notification");
            }
        });
        Ok(ChildProcess { events, stop })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Availability, ChildEvent, ChildFactory, ChildProcess, CHILD_EVENT_CAPACITY,
        MAX_RETAINED_VIOLATIONS, SeatbeltLogSupervisor,
    };
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use thegn_core::seatbelt_violation::{DaemonRunId, RunTag};
        use tokio::sync::mpsc;

    #[derive(Default)]
    struct FakeFactory {
        starts: AtomicUsize,
        stops: Arc<AtomicUsize>,
        child_events: Mutex<Vec<mpsc::Sender<ChildEvent>>>,
        unavailable: bool,
    }

    impl ChildFactory for FakeFactory {
        fn start(&self) -> io::Result<ChildProcess> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            if self.unavailable {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"));
            }
            let (event_tx, events) = mpsc::channel(CHILD_EVENT_CAPACITY);
            let stop = tokio_util::sync::CancellationToken::new();
            let child_stop = stop.clone();
            self.child_events.lock().unwrap().push(event_tx.clone());
            let stops = Arc::clone(&self.stops);
            // The fake's supervisor receives the same explicit exit notification
            // as the production child owner after the stop event.
            tokio::spawn(async move {
                child_stop.cancelled().await;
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
        for _ in 0..128 {
            if supervisor.violations().len() == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(supervisor.violations().len(), 1);
        tokio::task::yield_now().await;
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
        for _ in 0..256 {
            if supervisor
                .violations()
                .last()
                .is_some_and(|event| event.pid == MAX_RETAINED_VIOLATIONS as u32 + 4)
            {
                break;
            }
            tokio::task::yield_now().await;
        }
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
        assert_eq!(factory.starts.load(Ordering::SeqCst), 1);
        supervisor.shutdown().await;
    }
}
