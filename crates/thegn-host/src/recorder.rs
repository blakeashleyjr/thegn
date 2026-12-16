//! The host-loop asciicast recorder (`Action::ToggleRecorder`).
//!
//! The event loop never touches the file: `Recorder::start` only resolves
//! the recordings directory from the environment and spawns a named writer
//! thread, which creates the directory and the `.cast` file, writes the
//! header and then every frame through a buffered writer. Frames cross a
//! bounded queue with a nonblocking send; a writer that falls behind stops the
//! recording rather than stall rendering or drop diff frames silently. The
//! writer reports its one final outcome (saved path or failure) through the
//! caller's callback (THE-3518).

use std::ffi::OsString;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Instant;

use anyhow::{Context, Result};

/// Frames the loop may queue ahead of the writer before the recording stops.
const QUEUE_FRAMES: usize = 64;

const WRITER_THREAD_NAME: &str = "thegn-cast";

/// The writer's final word on one recording.
#[derive(Debug)]
pub enum Outcome {
    /// Every queued frame was written and flushed to this cast.
    Saved(PathBuf),
    /// Setup, a frame write or the final flush failed.
    Failed(String),
}

/// Why a frame was not queued; either way the recording is over and the
/// caller should drop the `Recorder`.
#[derive(Debug, PartialEq)]
pub enum FrameError {
    /// The writer fell behind by a full queue (slow or networked disk).
    FellBehind,
    /// The writer already stopped and reported its own outcome.
    WriterGone,
}

struct Frame {
    elapsed: f64,
    data: String,
}

pub struct Recorder {
    tx: SyncSender<Frame>,
    start: Instant,
}

/// Owns the single outstanding writer so a blocked filesystem cannot produce
/// an unbounded succession of recorder threads and queues.
#[derive(Default)]
pub(crate) struct RecorderWorkers {
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl RecorderWorkers {
    pub(crate) fn reap(&self) {
        let mut worker = self.worker.lock().unwrap_or_else(PoisonError::into_inner);
        if worker.as_ref().is_some_and(JoinHandle::is_finished)
            && let Some(worker) = worker.take()
            && let Err(error) = worker.join()
        {
            tracing::debug!(target: "thegn::lifecycle", ?error, "recording writer panicked");
        }
    }

    /// Wait for the final writer only after the event loop has returned.
    pub(crate) fn wait_until(&self, deadline: std::time::Instant) {
        loop {
            self.reap();
            let pending = self
                .worker
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_some();
            if !pending || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
        {
            tracing::warn!(target: "thegn::shutdown", "recording writer did not finish before the shutdown deadline");
        }
    }
}

/// The recordings directory under the XDG state home. An empty or relative
/// `XDG_STATE_HOME` is ignored, as the XDG spec requires, so a cast never
/// lands under the current directory.
pub(crate) fn recordings_dir_for(env: &dyn Fn(&str) -> Option<OsString>) -> PathBuf {
    let absolute_state = |key: &str| {
        env(key).filter(|value| key != "XDG_STATE_HOME" || Path::new(value).is_absolute())
    };
    thegn_core::util::xdg_state_home_for(thegn_core::sandbox_backend::host_os(), &absolute_state)
        .join("thegn/recordings")
}

impl Recorder {
    /// Start recording a `cols`x`rows` screen. Only spawns the writer; the
    /// directory and file are created on it.
    pub(crate) fn start(
        workers: &RecorderWorkers,
        cols: usize,
        rows: usize,
        report: impl FnOnce(Outcome) + Send + 'static,
    ) -> Result<Self> {
        let dir = recordings_dir_for(&|key| std::env::var_os(key));
        Self::start_in(workers, dir, cols, rows, report)
    }

    fn start_in(
        workers: &RecorderWorkers,
        dir: PathBuf,
        cols: usize,
        rows: usize,
        report: impl FnOnce(Outcome) + Send + 'static,
    ) -> Result<Self> {
        workers.reap();
        let mut worker = workers
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        anyhow::ensure!(worker.is_none(), "previous recording is still finalizing");
        let (tx, rx) = sync_channel(QUEUE_FRAMES);
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        *worker = Some(
            thegn_core::thread_name::try_spawn_named(WRITER_THREAD_NAME, move || {
                crate::platform::qos::set_self(crate::platform::qos::Qos::Background);
                report(run_writer(&dir, cols, rows, &shell, rx));
            })
            .context("start recording writer")?,
        );
        Ok(Self {
            tx,
            start: Instant::now(),
        })
    }

    /// Queue one rendered frame without blocking.
    pub fn write_frame(&mut self, data: &str) -> Result<(), FrameError> {
        if data.is_empty() {
            return Ok(());
        }
        let frame = Frame {
            elapsed: self.start.elapsed().as_secs_f64(),
            data: data.to_string(),
        };
        match self.tx.try_send(frame) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(FrameError::FellBehind),
            Err(TrySendError::Disconnected(_)) => Err(FrameError::WriterGone),
        }
    }

    /// Stop recording. The writer flushes the queued frames off the loop and
    /// reports the playable cast path through the start callback.
    pub fn finish(self) {
        drop(self.tx);
    }
}

fn run_writer(dir: &Path, cols: usize, rows: usize, shell: &str, rx: Receiver<Frame>) -> Outcome {
    let (path, file) = match create_cast(dir) {
        Ok(created) => created,
        Err(error) => return Outcome::Failed(format!("{error:#}")),
    };
    match write_cast(BufWriter::new(file), cols, rows, shell, rx) {
        Ok(()) => Outcome::Saved(path),
        Err(error) => Outcome::Failed(format!("{}: {error:#}", path.display())),
    }
}

fn create_cast(dir: &Path) -> Result<(PathBuf, std::fs::File)> {
    std::fs::create_dir_all(dir).context("create recordings directory")?;
    let timestamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
    (0u32..)
        .find_map(|suffix| {
            let path = dir.join(format!("thegn_{timestamp}_{suffix}.cast"));
            // Casts hold raw terminal output (echoed secrets included), so
            // create them with the platform's private-file policy.
            match crate::platform::create_private_file_new(&path) {
                Ok(file) => Some(Ok((path, file))),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(error) => Some(Err(error)),
            }
        })
        .context("recording filename space exhausted")?
        .context("create cast file")
}

fn write_cast(
    mut file: impl Write,
    cols: usize,
    rows: usize,
    shell: &str,
    rx: Receiver<Frame>,
) -> Result<()> {
    // Asciinema v2 header
    let header = serde_json::json!({
        "version": 2,
        "width": cols,
        "height": rows,
        "timestamp": chrono::Utc::now().timestamp(),
        "env": {
            "TERM": "thegn",
            "SHELL": shell
        }
    });
    writeln!(file, "{header}").context("write cast header")?;
    // Ends when the loop drops its sender (finish, or the recorder dropped).
    for frame in rx {
        let line = serde_json::json!([frame.elapsed, "o", frame.data]);
        writeln!(file, "{line}").context("write cast frame")?;
    }
    file.flush().context("flush cast file")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::sync::mpsc;
    use std::time::Duration;

    fn reporter() -> (
        impl FnOnce(Outcome) + Send + 'static,
        mpsc::Receiver<Outcome>,
    ) {
        let (tx, rx) = mpsc::channel();
        (
            move |outcome| tx.send(outcome).expect("test keeps the receiver"),
            rx,
        )
    }

    fn outcome(rx: &mpsc::Receiver<Outcome>) -> Outcome {
        rx.recv_timeout(Duration::from_secs(10))
            .expect("writer reports an outcome")
    }

    #[test]
    fn repeated_recordings_finalize_as_playable_casts() {
        let dir = tempfile::tempdir().expect("temporary recordings directory");
        let mut paths = Vec::new();
        for payload in ["first frame", "second frame"] {
            let (report, rx) = reporter();
            let workers = RecorderWorkers::default();
            let mut recorder =
                Recorder::start_in(&workers, dir.path().to_path_buf(), 80, 24, report)
                    .expect("start");
            recorder.write_frame(payload).expect("queue frame");
            recorder.finish();
            match outcome(&rx) {
                Outcome::Saved(path) => paths.push(path),
                Outcome::Failed(error) => panic!("recording failed: {error}"),
            }
        }

        assert_ne!(paths[0], paths[1], "each start creates a fresh cast");
        for (path, expected) in paths.iter().zip(["first frame", "second frame"]) {
            let contents = std::fs::read_to_string(path).expect("read finalized cast");
            let mut lines = contents.lines();
            let header: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
            assert_eq!(header["version"], 2);
            assert_eq!(header["width"], 80);
            let frame: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
            assert_eq!(frame[1], "o");
            assert_eq!(frame[2], expected);
            assert!(lines.next().is_none());
        }
    }

    #[test]
    fn start_and_frames_never_touch_the_disk_on_the_caller() {
        // A directory that cannot be created: the start still succeeds on the
        // caller (no create_dir_all there); the writer reports the failure.
        let file = tempfile::NamedTempFile::new().expect("blocking file");
        let dir = file.path().join("recordings");
        let (report, rx) = reporter();
        let workers = RecorderWorkers::default();
        let mut recorder =
            Recorder::start_in(&workers, dir, 80, 24, report).expect("start never does I/O");
        match outcome(&rx) {
            Outcome::Failed(error) => {
                assert!(error.contains("create recordings directory"), "{error}");
            }
            Outcome::Saved(path) => panic!("unexpected cast at {}", path.display()),
        }
        assert_eq!(recorder.write_frame("frame"), Err(FrameError::WriterGone));
    }

    #[test]
    fn a_writer_that_falls_behind_stops_instead_of_blocking() {
        let (tx, _rx) = sync_channel(QUEUE_FRAMES);
        let mut recorder = Recorder {
            tx,
            start: Instant::now(),
        };
        for _ in 0..QUEUE_FRAMES {
            recorder.write_frame("frame").expect("queue has room");
        }
        assert_eq!(recorder.write_frame("frame"), Err(FrameError::FellBehind));
    }

    #[test]
    fn a_full_queue_surfaces_the_warning_without_another_event() {
        let (tx, _rx) = sync_channel(QUEUE_FRAMES);
        let mut recorder = Recorder {
            tx,
            start: Instant::now(),
        };
        for _ in 0..QUEUE_FRAMES {
            recorder.write_frame("frame").expect("queue has room");
        }
        assert_eq!(
            recorder.write_frame("overflow"),
            Err(FrameError::FellBehind)
        );

        let mut toasts = crate::toast::Toasts::default();
        let damage = crate::run::push_recorder_overflow_warning(&mut toasts, Instant::now());
        assert!(damage, "the loop must retain damage for the warning frame");
        let mut surface = termwiz::surface::Surface::new(80, 24);
        toasts.render(
            &mut surface,
            crate::compositor::Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
        );
        let text = surface
            .screen_lines()
            .iter()
            .map(|line| line.as_str().into_owned())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Recording stopped: the disk could not keep up"));
    }

    struct FailingWriter {
        writes: usize,
    }

    impl Write for FailingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            // `writeln!` may split one line over several writes: accept the
            // whole header line, then fail the first frame write.
            if self.writes == 0 {
                if buf.contains(&b'\n') {
                    self.writes = 1;
                }
                Ok(buf.len())
            } else {
                Err(io::Error::other("injected frame write failure"))
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::other("injected flush failure"))
        }
    }

    struct FailingFlush(Vec<u8>);

    impl Write for FailingFlush {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::other("injected flush failure"))
        }
    }

    #[test]
    fn frame_write_failure_is_reported_by_the_writer() {
        let (tx, rx) = sync_channel(1);
        tx.send(Frame {
            elapsed: 0.1,
            data: "frame".to_string(),
        })
        .expect("queue frame for injected failure");
        drop(tx);
        let error = write_cast(FailingWriter { writes: 0 }, 80, 24, "/bin/sh", rx).unwrap_err();
        assert!(format!("{error:#}").contains("write cast frame"));
        assert!(format!("{error:#}").contains("injected frame write failure"));
    }

    #[test]
    fn cast_file_is_owner_only() {
        let dir = tempfile::tempdir().expect("temporary recordings directory");
        let (path, _file) = create_cast(dir.path()).expect("create cast");
        assert!(
            crate::platform::is_owner_only(&path),
            "cast file {} is group/world accessible",
            path.display()
        );
    }

    #[test]
    fn restart_is_rejected_while_the_previous_writer_is_blocked() {
        let dir = tempfile::tempdir().expect("temporary recordings directory");
        let workers = RecorderWorkers::default();
        let (release_tx, release_rx) = mpsc::channel();
        let (started_tx, started_rx) = mpsc::channel();
        let blocked = std::thread::spawn(move || {
            started_tx.send(()).expect("test keeps started receiver");
            release_rx.recv().expect("test releases blocked writer");
        });
        *workers.worker.lock().unwrap() = Some(blocked);
        started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("worker is blocked before restart");

        let (report, _rx) = reporter();
        let result = Recorder::start_in(&workers, dir.path().to_path_buf(), 80, 24, report);
        assert!(result.is_err(), "a blocked writer must prevent a restart");

        release_tx.send(()).expect("release blocked writer");
        workers.wait_until(Instant::now() + Duration::from_secs(1));
        let (report, rx) = reporter();
        let recorder = Recorder::start_in(&workers, dir.path().to_path_buf(), 80, 24, report)
            .expect("restart after the prior writer exits");
        recorder.finish();
        workers.wait_until(Instant::now() + Duration::from_secs(1));
        assert!(matches!(outcome(&rx), Outcome::Saved(_)));
    }

    #[test]
    fn shutdown_waits_for_queued_frames_to_be_flushed() {
        let dir = tempfile::tempdir().expect("temporary recordings directory");
        let workers = RecorderWorkers::default();
        let (report, rx) = reporter();
        let mut recorder =
            Recorder::start_in(&workers, dir.path().to_path_buf(), 80, 24, report).expect("start");
        recorder
            .write_frame("queued before quit")
            .expect("queue frame");
        recorder.finish();

        workers.wait_until(Instant::now() + Duration::from_secs(1));
        match outcome(&rx) {
            Outcome::Saved(path) => {
                let contents = std::fs::read_to_string(path).expect("read finalized cast");
                assert!(contents.contains("queued before quit"));
            }
            Outcome::Failed(error) => panic!("recording failed during shutdown: {error}"),
        }
    }

    #[test]
    fn finalization_failure_is_reported_by_the_writer() {
        let (tx, rx) = sync_channel(1);
        drop(tx);
        let error = write_cast(FailingFlush(Vec::new()), 80, 24, "/bin/sh", rx).unwrap_err();
        assert!(format!("{error:#}").contains("flush cast file"));
    }

    #[test]
    fn an_empty_or_relative_state_home_is_ignored() {
        for state in ["", "relative/state"] {
            let env = |key: &str| match key {
                "XDG_STATE_HOME" => Some(OsString::from(state)),
                "HOME" => Some(OsString::from("/home/u")),
                "LOCALAPPDATA" => Some(OsString::from(r"C:\Users\u\AppData\Local")),
                _ => None,
            };
            let dir = recordings_dir_for(&env);
            assert!(dir.is_absolute(), "{state:?} resolved to {}", dir.display());
            if cfg!(unix) {
                assert_eq!(dir, PathBuf::from("/home/u/.local/state/thegn/recordings"));
            }
            #[cfg(windows)]
            assert_eq!(
                dir,
                PathBuf::from(r"C:\Users\u\AppData\Local\thegn\recordings")
            );
        }
        let env = |key: &str| (key == "XDG_STATE_HOME").then(|| OsString::from("/srv/state"));
        if cfg!(unix) {
            assert_eq!(
                recordings_dir_for(&env),
                PathBuf::from("/srv/state/thegn/recordings")
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_state_home_falls_back_to_local_app_data() {
        let env = |key: &str| match key {
            "USERPROFILE" => Some(OsString::from(r"C:\Users\u")),
            _ => None,
        };
        assert_eq!(
            recordings_dir_for(&env),
            PathBuf::from(r"C:\Users\u\AppData\Local\thegn\recordings")
        );
    }
}
