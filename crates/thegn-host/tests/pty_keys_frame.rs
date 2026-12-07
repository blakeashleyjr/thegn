#![cfg(unix)]

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::{Config, Term};
use alacritty_terminal::vte::ansi::Processor;
use portable_pty::{Child, MasterPty, PtySize};
use thegn_core::testenv::{IsolatedState, state_env_all};

const PTY_DEADLINE: Duration = Duration::from_secs(10);
const ROWS: u16 = 50;
const COLS: u16 = 140;

struct Size {
    rows: usize,
    cols: usize,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

/// A test-local Alacritty terminal that decodes the real binary's PTY frames.
struct AlacrittyEmulator {
    term: Term<VoidListener>,
    parser: Processor,
}

impl AlacrittyEmulator {
    fn new() -> Self {
        let size = Size {
            rows: ROWS as usize,
            cols: COLS as usize,
        };
        Self {
            term: Term::new(
                Config {
                    scrolling_history: 0,
                    ..Default::default()
                },
                &size,
                VoidListener,
            ),
            parser: Processor::new(),
        }
    }

    fn advance(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.term, bytes);
    }

    fn text(&self) -> String {
        let grid = self.term.grid();
        (0..grid.screen_lines())
            .map(|row| {
                (0..grid.columns())
                    .map(|col| grid[Point::new(Line(row as i32), Column(col))].c)
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

struct PtyApp {
    child: Box<dyn Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    _master: Box<dyn MasterPty + Send>,
    output: Arc<Mutex<Vec<u8>>>,
    reader: Option<thread::JoinHandle<()>>,
    emulator: AlacrittyEmulator,
    fed: usize,
    deadline: Instant,
}

impl PtyApp {
    fn start(state: &IsolatedState) -> Self {
        let runtime = state.root().join("runtime");
        std::fs::create_dir(&runtime).expect("create isolated runtime directory");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700))
                .expect("restrict runtime directory");
        }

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
        for (key, value) in state_env_all(state.root()) {
            command.env(key, value);
        }
        command.env("PATH", std::env::var_os("PATH").expect("PATH is available"));
        command.env("XDG_RUNTIME_DIR", &runtime);
        command.env("THEGN_DIR", state.root().join(".thegn"));
        command.env(thegn_core::util::THEGN_CONFIG_DIR_ENV, "");
        command.env("THEGN_SANDBOX_ENABLED", "0");
        command.env("TERM", "xterm-256color");
        for key in [
            "THEGN_LOG",
            "THEGN_DATABASE_MIGRATION_EXECUTABLE",
            "THEGN_DATABASE_MIGRATION_AUTHORITY",
            "THEGN_DISPATCH_CAPABILITY",
            "THEGN_WORKTREE",
            "THEGN_BENCH_FIRST_FRAME_EXIT",
        ] {
            command.env_remove(key);
        }

        let child = pair.slave.spawn_command(command).expect("spawn thegn in PTY");
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().expect("clone PTY reader");
        let writer = pair.master.take_writer().expect("open PTY writer");
        let output = Arc::new(Mutex::new(Vec::new()));
        let output_reader = Arc::clone(&output);
        let reader = thread::Builder::new()
            .name("thegn-pty-keys-frame".into())
            .spawn(move || {
                let mut buffer = [0_u8; 4096];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(count) => output_reader
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .extend_from_slice(&buffer[..count]),
                    }
                }
            })
            .expect("start PTY reader");

        Self {
            child,
            writer,
            _master: pair.master,
            output,
            reader: Some(reader),
            emulator: AlacrittyEmulator::new(),
            fed: 0,
            deadline: Instant::now() + PTY_DEADLINE,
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
        self.emulator.text()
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
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    panic!("thegn exited before {label} (code {})\n{frame}", status.exit_code());
                }
                Ok(None) => {}
                Err(error) => panic!("could not poll thegn before {label}: {error}\n{frame}"),
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn stop(&mut self) {
        match self.child.try_wait() {
            Ok(Some(_)) => {}
            Ok(None) => {
                if let Err(error) = self.child.kill() {
                    eprintln!("could not stop thegn PTY child: {error}");
                }
                if let Err(error) = self.child.wait() {
                    eprintln!("could not reap thegn PTY child: {error}");
                }
            }
            Err(error) => {
                eprintln!("could not poll thegn PTY child during cleanup: {error}");
                if let Err(error) = self.child.kill() {
                    eprintln!("could not stop thegn PTY child: {error}");
                }
                if let Err(error) = self.child.wait() {
                    eprintln!("could not reap thegn PTY child: {error}");
                }
            }
        }
        if let Some(reader) = self.reader.take() {
            reader.join().expect("join PTY reader");
        }
    }
}

impl Drop for PtyApp {
    fn drop(&mut self) {
        self.stop();
    }
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the PTY test owns and synchronously reaps its isolated CLI child"
)]
fn pty_first_frame_has_masthead_and_sidebar() {
    let state = IsolatedState::new();
    let mut app = PtyApp::start(&state);
    let frame = app.wait_for("first frame", |frame| frame.contains("thegn"));
    assert!(frame.contains("WORKSPACES"), "sidebar missing from frame:\n{frame}");
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the PTY test owns and synchronously reaps its isolated CLI child"
)]
fn pty_palette_open_then_esc_closes() {
    let state = IsolatedState::new();
    let mut app = PtyApp::start(&state);
    let initial = app.wait_for("first frame", |frame| frame.contains("WORKSPACES"));
    app.send(b"\0"); // Ctrl+Space opens the command palette.
    let opened = app.wait_for("palette", |frame| frame.contains("New worktree"));
    assert_ne!(opened, initial, "palette key left the frame unchanged");
    app.send(b"\x1b");
    let closed = app.wait_for("palette close", |frame| {
        frame.contains("WORKSPACES") && !frame.contains("New worktree")
    });
    assert_ne!(closed, opened, "Escape left the palette frame unchanged");
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the PTY test owns and synchronously reaps its isolated CLI child"
)]
fn pty_help_key_shows_help() {
    let state = IsolatedState::new();
    let mut app = PtyApp::start(&state);
    app.wait_for("first frame", |frame| frame.contains("WORKSPACES"));
    app.send(b"\x1bOP"); // F1 opens help on xterm-compatible terminals.
    app.wait_for("help", |frame| frame.contains("Help") || frame.contains("HELP"));
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "the PTY test owns and synchronously reaps its isolated CLI child"
)]
fn pty_quit_asks_confirm() {
    let state = IsolatedState::new();
    let mut app = PtyApp::start(&state);
    app.wait_for("first frame", |frame| frame.contains("WORKSPACES"));
    app.send(b"\x11"); // Ctrl+Q asks before detaching when ui.confirm_quit is enabled.
    app.wait_for("quit confirmation", |frame| frame.contains("Quit thegn?"));
}
