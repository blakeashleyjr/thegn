//! A terminal UI attached to a remote server is a pure client: it draws the
//! server's zones, shows a placeholder for the rest, and never opens the local
//! database or runs local git or forge tools (THE-3732).
//!
//! Two isolated roots stand in for the two machines. The server runs
//! `thegn serve` over root A; the UI runs under a PTY over root B, which starts
//! empty and is walked afterwards. `git` and `gh` on the UI's `PATH` are shims
//! that record every launch, so the check does not rest on the process's own
//! counters alone.

#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use thegn_core::store::WorkspaceStore;
use thegn_core::testenv::state_env_all;
use thegn_term::emulator::{AlacrittyEmulator, PaneEmulator};

const ROWS: u16 = 45;
const COLS: u16 = 200;
/// Generous: a debug build on a loaded machine. Every wait ends as soon as its
/// condition holds.
const DEADLINE: Duration = Duration::from_secs(60);
const SERVER_PROJECT: &str = "only-on-server";
/// The project's one worktree sits outside the managed directory, so the sidebar
/// folds it into this group.
const SERVER_WORKTREE_ROW: &str = "Other (1)";
const PLACEHOLDER: &str = "not available on a remote server yet";

struct Server(Child);

impl Drop for Server {
    #[expect(
        clippy::disallowed_methods,
        reason = "test teardown reaps the owned serve child it spawned"
    )]
    fn drop(&mut self) {
        // The state root is a throwaway, so a hard stop loses nothing.
        if self.0.kill().is_ok() {
            self.0.wait().expect("reap the owned serve child");
        }
    }
}

/// One stand-in machine: its own home, state, config and runtime directory.
struct Machine {
    root: tempfile::TempDir,
    runtime: tempfile::TempDir,
}

impl Machine {
    fn new() -> Self {
        let machine = Self {
            root: tempfile::tempdir_in("/tmp").expect("machine root"),
            runtime: tempfile::tempdir_in("/tmp").expect("machine runtime directory"),
        };
        std::fs::create_dir(machine.path("cwd")).expect("working directory");
        machine
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn env(&self) -> Vec<(String, std::ffi::OsString)> {
        let mut env: Vec<(String, std::ffi::OsString)> = state_env_all(self.root.path())
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value.into_os_string()))
            .collect();
        let mut push = |key: &str, value: std::ffi::OsString| env.push((key.to_owned(), value));
        push("XDG_RUNTIME_DIR", self.runtime.path().into());
        push("XDG_CACHE_HOME", self.path("cache").into());
        push("THEGN_DIR", self.path("app").into());
        push("THEGN_SANDBOX_ENABLED", "0".into());
        push("THEGN_NO_MIGRATE", "1".into());
        push("PATH", std::env::var_os("PATH").unwrap_or_default());
        // env_clear drops NEXTEST; without it the child's THE-744 guard takes
        // the temporary state root for the real one.
        if let Some(nextest) = std::env::var_os("NEXTEST") {
            push("NEXTEST", nextest);
        }
        env
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_thegn"));
        command
            .env_clear()
            .envs(self.env())
            .current_dir(self.path("cwd"));
        command
    }
}

fn start_server(machine: &Machine) -> (Server, std::net::SocketAddr) {
    let mut child = machine
        .command()
        .args(["serve", "--bind", "127.0.0.1:0"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start thegn serve");
    let stdout = child.stdout.take().expect("serve stdout is piped");
    let server = Server(child);
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("thegn-t-srvout".into())
        .spawn(move || {
            // Keeps draining after the address is found, so serve never blocks.
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Some(addr) = line
                    .split_once("listening on ")
                    .and_then(|(_, rest)| rest.split_once(" ("))
                    .and_then(|(addr, _)| addr.parse().ok())
                    && tx.send(addr).is_err()
                {
                    break;
                }
            }
        })
        .expect("read serve output");
    let addr = rx
        .recv_timeout(DEADLINE)
        .expect("serve announces its address");
    (server, addr)
}

/// Mint a token the way a user does: `pair new --preset tui`, then redeem.
#[expect(
    clippy::disallowed_methods,
    reason = "process test waits for its isolated CLI child"
)]
async fn tui_token(server: &Machine, addr: std::net::SocketAddr) -> String {
    let output = server
        .command()
        .args(["pair", "new", "--preset", "tui"])
        .output()
        .expect("run pair new");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "pair new failed: {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let code = stdout
        .lines()
        .find_map(|line| {
            thegn_core::control::PairingUrl::parse(&line[line.find("thegn://pair?")?..])
        })
        .unwrap_or_else(|| panic!("no pairing URL in {stdout}"))
        .code;
    let anonymous = thegn_svc::control::client::ControlClient::new(
        thegn_svc::control::client::ControlAddr::Tcp {
            addr: addr.to_string(),
            token: String::new(),
        },
    );
    let granted = anonymous.pair(&code, "itest").await.expect("redeem");
    assert_eq!(granted["scopes"], "read,write,git,exec");
    granted["token"].as_str().expect("a token").to_owned()
}

/// Put `git` and `gh` shims first on the UI's `PATH`. Each launch appends a
/// line to the returned log and fails, as a missing tool would.
fn tool_shims(machine: &Machine) -> (std::ffi::OsString, PathBuf) {
    let bin = machine.path("shims");
    let log = machine.path("tool-launches.log");
    std::fs::create_dir(&bin).expect("shim directory");
    for tool in ["git", "gh"] {
        let shim = bin.join(tool);
        std::fs::write(
            &shim,
            format!(
                "#!/bin/sh\necho \"{tool} $*\" >> '{}'\nexit 1\n",
                log.display()
            ),
        )
        .expect("write shim");
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755))
            .expect("make shim executable");
    }
    let rest = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&rest)))
        .expect("join PATH");
    (path, log)
}

/// The UI under a PTY, with its screen kept in an emulator.
struct Tui {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    input: Box<dyn Write + Send>,
    screen: Arc<Mutex<AlacrittyEmulator>>,
    _master: Box<dyn portable_pty::MasterPty + Send>,
}

impl Tui {
    fn start(command: portable_pty::CommandBuilder) -> Self {
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: ROWS,
                cols: COLS,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open PTY");
        let child = pair.slave.spawn_command(command).expect("start the UI");
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().expect("PTY reader");
        let input = pair.master.take_writer().expect("PTY writer");
        let screen = Arc::new(Mutex::new(AlacrittyEmulator::new(ROWS, COLS, 0)));
        let feed = Arc::clone(&screen);
        std::thread::Builder::new()
            .name("thegn-t-tuiout".into())
            .spawn(move || {
                let mut buffer = [0_u8; 8192];
                while let Ok(count @ 1..) = reader.read(&mut buffer) {
                    feed.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .advance(&buffer[..count]);
                }
            })
            .expect("read the UI's output");
        Self {
            child,
            input,
            screen,
            _master: pair.master,
        }
    }

    fn text(&self) -> String {
        let screen = self
            .screen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut text = String::new();
        for row in 0..ROWS {
            for col in 0..COLS {
                match screen.cell(row, col) {
                    Some(cell) if !cell.text.is_empty() => text.push_str(&cell.text),
                    _ => text.push(' '),
                }
            }
            text.push('\n');
        }
        text
    }

    fn wait_for(&mut self, what: &str, mut done: impl FnMut(&str) -> bool) {
        let deadline = Instant::now() + DEADLINE;
        loop {
            let text = self.text();
            if done(&text) {
                return;
            }
            let exited = self.child.try_wait().expect("poll the UI");
            assert!(
                exited.is_none() && Instant::now() < deadline,
                "waiting for {what}; exit: {exited:?}; screen:\n{text}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn send(&mut self, keys: &[u8]) {
        self.input.write_all(keys).expect("type into the UI");
        self.input.flush().expect("flush keys");
    }

    /// SIGTERM is a detach: the loop unwinds and runs its shutdown steps.
    fn quit(&mut self) -> portable_pty::ExitStatus {
        let pid = self.child.process_id().expect("the UI has a pid");
        // SAFETY: pid is this struct's live, unreaped child.
        assert_eq!(
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) },
            0,
            "SIGTERM reaches the UI"
        );
        let deadline = Instant::now() + DEADLINE;
        loop {
            if let Some(status) = self.child.try_wait().expect("poll the UI") {
                return status;
            }
            assert!(Instant::now() < deadline, "the UI did not quit");
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for Tui {
    fn drop(&mut self) {
        // Already reaped after `quit`; otherwise a failed assertion got here.
        if matches!(self.child.try_wait(), Ok(None)) && self.child.kill().is_ok() {
            self.child.wait().expect("reap the UI");
        }
    }
}

fn files_below(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(next) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&next) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                dirs.push(entry.path());
            } else {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    files
}

#[tokio::test(flavor = "multi_thread")]
async fn remote_ui_draws_the_server_and_leaves_this_machine_alone() {
    let server = Machine::new();
    let project = server.path(SERVER_PROJECT);
    let worktree = server.path("worktree");
    std::fs::create_dir(&project).expect("server project");
    std::fs::create_dir(&worktree).expect("server worktree");
    {
        let db = thegn_core::db::Db::open_at(&server.path("state/thegn/thegn.db"))
            .expect("server database");
        db.put_workspace(&project.to_string_lossy(), SERVER_PROJECT, "dir")
            .expect("register the server's project");
        db.put_worktree(
            &format!("{SERVER_PROJECT}/streamed"),
            &project.to_string_lossy(),
            &worktree.to_string_lossy(),
            "streamed",
            None,
            None,
        )
        .expect("register the server's worktree");
    }
    let (_serve, addr) = start_server(&server);
    let token = tui_token(&server, addr).await;

    let client = Machine::new();
    let (path, launches) = tool_shims(&client);
    // A repository under the UI's feet: a local build would open it.
    std::fs::create_dir(client.path("cwd/.git")).expect("client repository");
    let mut command = portable_pty::CommandBuilder::new(env!("CARGO_BIN_EXE_thegn"));
    command.env_clear();
    for (key, value) in client.env() {
        command.env(key, value);
    }
    command.cwd(client.path("cwd"));
    command.env("PATH", path);
    command.env("TERM", "xterm-256color");
    command.env("THEGN_CONNECT_TOKEN", token);
    command.env("THEGN_LOG", "warn,thegn::remote=info");
    command.args(["--connect", &format!("http://{addr}")]);
    let mut ui = Tui::start(command);

    // The sidebar is the server's; the panel and the center say they cannot be.
    ui.wait_for("the server's worktree and two placeholders", |screen| {
        screen.contains(SERVER_PROJECT)
            && screen.contains(SERVER_WORKTREE_ROW)
            && screen.matches(PLACEHOLDER).count() >= 2
    });
    // Actions that need a local session are refused, not run: a new worktree
    // (Alt+w) would open a wizard over local git.
    ui.send(b"\x1bw");
    ui.wait_for("the refusal in the status bar", |screen| {
        screen.matches(PLACEHOLDER).count() >= 3
    });
    // A layout change (Ctrl+Alt+s: full sidebar to rail) is this client's own state and
    // lands under the server's id.
    ui.send(b"\x1b\x13");
    let clients = client.path("state/thegn/clients");
    ui.wait_for("the saved client preferences", |_| {
        files_below(&clients)
            .iter()
            .any(|file| file.ends_with("client-prefs.json"))
    });
    let status = ui.quit();
    let files = files_below(client.root.path());
    let log: String = files
        .iter()
        .filter(|file| file.extension().is_some_and(|ext| ext == "log"))
        .map(|file| std::fs::read_to_string(file).unwrap_or_default())
        .collect();
    assert!(status.success(), "the UI failed: {status:?}\n{log}");

    assert_eq!(
        std::fs::read_to_string(&launches).unwrap_or_default(),
        "",
        "the UI launched local git or gh"
    );
    let counts = log
        .lines()
        .find(|line| line.contains("remote mode local-access counts"))
        .unwrap_or_else(|| panic!("no shutdown counts in the log {files:?}:\n{log}"));
    for zero in ["db_opens=0", "git=0", "forge=0"] {
        assert!(counts.contains(zero), "{counts}");
    }
    let state = client.path("state");
    let stray: Vec<&PathBuf> = files
        .iter()
        .filter(|file| file.starts_with(&state))
        .filter(|file| !file.starts_with(&clients))
        .filter(|file| !file.starts_with(state.join("thegn/logs")))
        .collect();
    assert!(stray.is_empty(), "local state was touched: {stray:?}");
    let servers = std::fs::read_dir(&clients).expect("client root").count();
    assert_eq!(servers, 1, "one server, one client root");
}
