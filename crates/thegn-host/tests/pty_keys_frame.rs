#![cfg(unix)]

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::{Child, MasterPty, PtySize};
use thegn_core::testenv::{IsolatedState, state_env_all};
use thegn_host::emulator::{AlacrittyEmulator, PaneEmulator};

const PTY_DEADLINE: Duration = Duration::from_secs(10);
const PTY_CLEANUP_DEADLINE: Duration = Duration::from_secs(1);
const ROWS: u16 = 50;
const COLS: u16 = 140;

struct ChildGuard {
    child: Box<dyn Child + Send + Sync>,
    reader_stop: Arc<AtomicBool>,
    reader_started: Arc<AtomicBool>,
    reader_done: Arc<AtomicBool>,
    deadline: Instant,
}

impl ChildGuard {
    fn stop(&mut self) {
        self.reader_stop.store(true, Ordering::Release);
        match self.child.try_wait() {
            Ok(Some(_)) => {}
            Ok(None) => {
                if let Err(error) = self.child.kill() {
                    tracing::warn!(%error, "could not stop thegn PTY child");
                }
            }
            Err(error) => {
                tracing::warn!(%error, "could not poll thegn PTY child during cleanup");
                if let Err(error) = self.child.kill() {
                    tracing::warn!(%error, "could not stop thegn PTY child");
                }
            }
        }

        while Instant::now() < self.deadline {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => thread::sleep(Duration::from_millis(5)),
                Err(error) => {
                    tracing::warn!(%error, "could not reap thegn PTY child before cleanup deadline");
                    break;
                }
            }
        }
        if self.reader_started.load(Ordering::Acquire) {
            while !self.reader_done.load(Ordering::Acquire) && Instant::now() < self.deadline {
                thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

struct PtyApp {
    child: ChildGuard,
    writer: Box<dyn Write + Send>,
    _master: Box<dyn MasterPty + Send>,
    output: Arc<Mutex<Vec<u8>>>,
    reader: Option<thread::JoinHandle<()>>,
    reader_done: Arc<AtomicBool>,
    emulator: AlacrittyEmulator,
    fed: usize,
    deadline: Instant,
}

impl PtyApp {
    fn start(state: &IsolatedState) -> Self {
        let runtime = state.root().join("runtime");
        std::fs::create_dir(&runtime).expect("create isolated runtime directory");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700))
            .expect("restrict runtime directory");

        let pair = portable_pty::native_pty_system()
            .openpty(PtySize {
                rows: ROWS,
                cols: COLS,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open thegn PTY");
        let mut command = portable_pty::CommandBuilder::new(env!("CARGO_BIN_EXE_thegn"));
        command.cwd(state.root());
        command.env_clear();
        for (key, value) in state_env_all(state.root()) {
            command.env(key, value);
        }
        command.env("PATH", std::env::var_os("PATH").expect("PATH is available"));
        command.env("XDG_RUNTIME_DIR", &runtime);
        command.env("THEGN_DIR", state.root().join(".thegn"));
        command.env(thegn_core::util::THEGN_CONFIG_DIR_ENV, "");
        command.env("THEGN_SANDBOX_ENABLED", "0");
        command.env("THEGN_SKIP_ONBOARDING", "1");
        command.env("THEGN_NO_DAEMON", "1");
        command.env("TERM", "xterm-256color");
        command.env("LANG", "C");
        command.env("LC_ALL", "C");
        if let Some(nextest) = std::env::var_os("NEXTEST") {
            command.env("NEXTEST", nextest);
        }

        let deadline = Instant::now() + PTY_DEADLINE;
        let cleanup_deadline = Instant::now() + PTY_CLEANUP_DEADLINE;
        let reader_stop = Arc::new(AtomicBool::new(false));
        let reader_started = Arc::new(AtomicBool::new(false));
        let reader_done = Arc::new(AtomicBool::new(false));
        let child = pair
            .slave
            .spawn_command(command)
            .expect("spawn thegn in PTY");
        let child = ChildGuard {
            child,
            reader_stop: Arc::clone(&reader_stop),
            reader_started: Arc::clone(&reader_started),
            reader_done: Arc::clone(&reader_done),
            deadline: cleanup_deadline,
        };
        drop(pair.slave);
        let master_fd = pair
            .master
            .as_raw_fd()
            .expect("PTY master exposes its file descriptor");
        let mut reader = pair.master.try_clone_reader().expect("clone PTY reader");
        let writer = pair.master.take_writer().expect("open PTY writer");
        let output = Arc::new(Mutex::new(Vec::new()));
        let output_reader = Arc::clone(&output);
        let stop_reader = Arc::clone(&reader_stop);
        let done_reader = Arc::clone(&reader_done);
        let reader = thread::Builder::new()
            .name("thegn-pty-keys-frame".into())
            .spawn(move || {
                let mut buffer = [0_u8; 4096];
                while !stop_reader.load(Ordering::Acquire) {
                    let mut descriptor = libc::pollfd {
                        fd: master_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    // Polling keeps teardown cancellable if a descendant retains the PTY slave.
                    // SAFETY: `master_fd` comes from the live PTY master kept by `PtyApp`, and
                    // `descriptor` is a valid, exclusively borrowed pollfd for this call.
                    let ready = unsafe { libc::poll(&mut descriptor, 1, 50) };
                    if ready == 0 {
                        continue;
                    }
                    if ready < 0 {
                        if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
                        {
                            continue;
                        }
                        break;
                    }
                    match reader.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(count) => output_reader
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .extend_from_slice(&buffer[..count]),
                    }
                }
                done_reader.store(true, Ordering::Release);
            })
            .expect("start PTY reader");
        reader_started.store(true, Ordering::Release);

        Self {
            child,
            writer,
            _master: pair.master,
            output,
            reader: Some(reader),
            reader_done,
            emulator: AlacrittyEmulator::new(ROWS, COLS, 0),
            fed: 0,
            deadline,
        }
    }

    fn send(&mut self, keys: &[u8]) {
        self.writer.write_all(keys).expect("send keys to PTY");
        self.writer.flush().expect("flush PTY keys");
    }

    fn frame(&mut self) -> String {
        let bytes = self
            .output
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(self.fed..)
            .unwrap_or_default()
            .to_vec();
        if !bytes.is_empty() {
            self.emulator.advance(&bytes);
            self.fed += bytes.len();
        }
        frame_text(&self.emulator)
    }

    fn wait_for(&mut self, label: &str, predicate: impl Fn(&str) -> bool) -> String {
        loop {
            let frame = self.frame();
            if predicate(&frame) {
                return frame;
            }
            assert!(
                Instant::now() < self.deadline,
                "PTY did not reach {label} within {PTY_DEADLINE:?}; frame:\n{frame}"
            );
            match self.child.child.try_wait() {
                Ok(Some(status)) => {
                    panic!(
                        "thegn exited before {label} (code {})\n{frame}",
                        status.exit_code()
                    );
                }
                Ok(None) => {}
                Err(error) => panic!("could not poll thegn before {label}: {error}\n{frame}"),
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for_help(&mut self) -> String {
        let mut retry_at = Instant::now();
        self.send(b"\x1bOP"); // F1 opens help on xterm-compatible terminals.
        loop {
            let frame = self.frame();
            if help_header_visible(&frame) {
                return frame;
            }
            assert!(
                Instant::now() < self.deadline,
                "help registry did not become ready within {PTY_DEADLINE:?}; frame:\n{frame}"
            );
            if Instant::now().duration_since(retry_at) >= Duration::from_millis(250) {
                self.send(b"\x1bOP");
                retry_at = Instant::now();
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn stop(&mut self) {
        self.child.stop();
        if let Some(reader) = self.reader.take() {
            if self.reader_done.load(Ordering::Acquire) {
                if reader.join().is_err() {
                    tracing::warn!("thegn PTY reader panicked");
                }
            }
        }
    }
}

impl Drop for PtyApp {
    fn drop(&mut self) {
        self.stop();
    }
}

fn frame_text(emulator: &AlacrittyEmulator) -> String {
    emulator
        .grid_snapshot()
        .unwrap_or_default()
        .into_iter()
        .map(|row| row.into_iter().map(|cell| cell.text).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

fn has_masthead(frame: &str) -> bool {
    frame
        .lines()
        .take(3)
        .any(|line| line.to_ascii_lowercase().contains("thegn"))
}

fn has_sidebar(frame: &str) -> bool {
    frame.lines().any(|line| {
        line.chars()
            .take(36)
            .collect::<String>()
            .contains("WORKSPACES")
    })
}

fn help_header_visible(frame: &str) -> bool {
    frame.lines().any(|line| {
        let header = line.to_ascii_lowercase();
        header.contains("help") && header.contains("f1")
    })
}

#[test]
fn pty_first_frame_has_masthead_and_sidebar() {
    let state = IsolatedState::new();
    let mut app = PtyApp::start(&state);
    let frame = app.wait_for("first frame", |frame| {
        has_masthead(frame) && has_sidebar(frame)
    });
    assert!(
        has_masthead(&frame),
        "masthead missing from top rows:\n{frame}"
    );
    assert!(
        has_sidebar(&frame),
        "sidebar missing from left region:\n{frame}"
    );
}

#[test]
fn pty_palette_open_then_esc_closes() {
    let state = IsolatedState::new();
    let mut app = PtyApp::start(&state);
    let initial = app.wait_for("first frame", has_sidebar);
    app.send(b"\0"); // Ctrl+Space opens the command palette.
    let opened = app.wait_for("palette", |frame| {
        frame.contains("type to search") && has_sidebar(frame)
    });
    app.send(b"\x1b");
    let closed = app.wait_for("palette close", |frame| {
        !frame.contains("type to search") && has_sidebar(frame)
    });
    assert!(initial.contains("WORKSPACES"));
    assert!(opened.contains("type to search"));
    assert!(
        !closed.contains("type to search"),
        "palette prompt remained after Escape:\n{closed}"
    );
}

#[test]
fn pty_help_key_shows_help() {
    let state = IsolatedState::new();
    let mut app = PtyApp::start(&state);
    app.wait_for("first frame", has_sidebar);
    let frame = app.wait_for_help();
    assert!(
        help_header_visible(&frame),
        "help overlay header missing:\n{frame}"
    );
    assert!(
        has_sidebar(&frame),
        "help overlay obscured the sidebar:\n{frame}"
    );
}

#[test]
fn pty_quit_asks_confirm() {
    let state = IsolatedState::new();
    let mut app = PtyApp::start(&state);
    app.wait_for("first frame", has_sidebar);
    app.send(b"\x11"); // Ctrl+Q asks before detaching when ui.confirm_quit is enabled.
    app.wait_for("quit confirmation", |frame| frame.contains("Quit thegn?"));
}
