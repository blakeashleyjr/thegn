#![cfg(unix)]
//! THE-4621: SIGKILL the pane daemon under a running TUI with a two-pane tab.
//! Both leaves must stay and get fresh shells, from one replacement daemon,
//! and the status line must name the daemon rather than a crashed pane.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use thegn_core::testenv::state_env_all;
use thegn_host::emulator::{AlacrittyEmulator, PaneEmulator};
use thegn_svc::control::client::{ControlAddr, ControlClient};

const STEP_DEADLINE: Duration = Duration::from_secs(20);
const SETUP_ATTEMPTS: usize = 5;
const SETTLED: Duration = Duration::from_secs(1);
const ROWS: u16 = 50;
/// Wide enough that the status segment shows the whole notice.
const COLS: u16 = 300;
/// Log lines of the TUI for each daemon process it starts and for each outage
/// status it publishes. They catch a losing launch that exits before `ps` looks
/// and a status that another one replaces between two frames.
const LAUNCHED: &str = "launched a pane daemon process";
const PUBLISHED: &str = "showing the pane daemon outage";
/// Statuses that must not stand in for the outage.
const WRONG_STATUSES: [&str; 2] = ["Pane crashed", "Session died with the daemon"];

/// The environment of the TUI.
fn child_env(root: &Path, runtime: &Path) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = state_env_all(root)
        .into_iter()
        .map(|(key, value)| (key.to_string(), value.to_string_lossy().into_owned()))
        .collect();
    let mut set = |key: &str, value: String| env.push((key.into(), value));
    set("PATH", std::env::var("PATH").expect("PATH is available"));
    set("XDG_RUNTIME_DIR", runtime.display().to_string());
    set("TMPDIR", root.display().to_string());
    set("THEGN_DIR", root.join(".thegn").display().to_string());
    set(thegn_core::util::THEGN_CONFIG_DIR_ENV, String::new());
    set("THEGN_SANDBOX_ENABLED", "0".into());
    set("THEGN_SKIP_ONBOARDING", "1".into());
    set("THEGN_INSTANCE", "dev".into());
    set(
        "THEGN_LOG",
        "thegn::daemon=debug,thegn::sandbox=debug,warn".into(),
    );
    set("SHELL", "/bin/sh".into());
    set("TERM", "xterm-256color".into());
    set("LANG", "C".into());
    set("LC_ALL", "C".into());
    // The child's THE-744 guard needs this to accept a temporary state root.
    if let Ok(nextest) = std::env::var("NEXTEST") {
        set("NEXTEST", nextest);
    }
    env
}

struct App {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    _master: Box<dyn portable_pty::MasterPty + Send>,
    output: Arc<Mutex<Vec<u8>>>,
    emulator: AlacrittyEmulator,
    fed: usize,
    /// The distinct loss counts and wrong statuses seen in any frame so far.
    statuses: BTreeSet<String>,
    runtime: PathBuf,
    rt: tokio::runtime::Runtime,
    client: ControlClient,
    /// Why the last roster read failed, if it did; part of every failure.
    roster_error: Option<String>,
    _db: thegn_core::db::Db,
}

impl App {
    #[expect(
        clippy::disallowed_methods,
        reason = "process test owns and reaps the git child"
    )]
    fn start(root: &Path) -> Self {
        let runtime = root.join("runtime");
        let cwd = root.join("repo");
        for dir in [&runtime, &cwd] {
            std::fs::create_dir(dir).expect("create isolated directory");
        }
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700))
            .expect("restrict runtime directory");
        // A binary outside an install only opens roots marked as one instance's.
        for marked in ["state/thegn", ".config/thegn", ".thegn"] {
            let dir = root.join(marked);
            std::fs::create_dir_all(&dir).expect("create instance root");
            std::fs::write(
                dir.join("instance"),
                "dev 00000000-0000-5000-8000-000000004621\n",
            )
            .expect("mark instance root");
        }
        let init = thegn_core::util::git_cmd(&cwd)
            .args(["init", "--quiet"])
            .envs(state_env_all(root))
            .output()
            .expect("initialize repository");
        assert!(init.status.success(), "git init failed");

        // Held for the whole test: processes that race to create a fresh database
        // can leave a CONFIG banner over the status line, or kill the TUI.
        let db = thegn_core::db::Db::open_at(&root.join("state/thegn/thegn.db"))
            .expect("seed the state database");
        let env = child_env(root, &runtime);
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: ROWS,
                cols: COLS,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open TUI PTY");
        let mut command = portable_pty::CommandBuilder::new(env!("CARGO_BIN_EXE_thegn"));
        command.cwd(&cwd);
        command.env_clear();
        for (key, value) in &env {
            command.env(key, value);
        }
        let child = pair.slave.spawn_command(command).expect("spawn the TUI");
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().expect("clone PTY reader");
        let writer = pair.master.take_writer().expect("open PTY writer");
        let output = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&output);
        // Ends with the PTY; nothing joins it, so a leaked slave cannot hang us.
        std::thread::Builder::new()
            .name("outage-pty-read".into())
            .spawn(move || {
                let mut buffer = [0_u8; 4096];
                while let Ok(count @ 1..) = reader.read(&mut buffer) {
                    sink.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .extend_from_slice(&buffer[..count]);
                }
            })
            .expect("start PTY reader");
        let socket = thegn_core::config::DaemonConfig::default()
            .socket_path(runtime.to_str(), &root.join("state/thegn"));
        Self {
            child,
            writer,
            _master: pair.master,
            output,
            emulator: AlacrittyEmulator::new(ROWS, COLS, 0),
            fed: 0,
            statuses: BTreeSet::new(),
            runtime,
            rt: tokio::runtime::Runtime::new().expect("test runtime"),
            client: ControlClient::new(ControlAddr::Unix(socket)),
            roster_error: None,
            _db: db,
        }
    }

    fn send(&mut self, keys: &[u8]) {
        self.writer.write_all(keys).expect("send keys to the TUI");
        self.writer.flush().expect("flush keys");
    }

    fn frame(&mut self) -> String {
        let bytes = self
            .output
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(self.fed..)
            .unwrap_or_default()
            .to_vec();
        if !bytes.is_empty() {
            self.emulator.advance(&bytes);
            self.fed += bytes.len();
        }
        let frame = self
            .emulator
            .grid_snapshot()
            .unwrap_or_default()
            .into_iter()
            .map(|row| row.into_iter().map(|cell| cell.text).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        for (_, rest) in frame
            .lines()
            .filter_map(|line| line.split_once("pane daemon stopped unexpectedly; "))
        {
            // A read can end in the middle of a repaint; skip a half-drawn line.
            if let Some((lost, _)) = rest.split_once(" lost") {
                self.statuses.insert(lost.to_owned());
            }
        }
        for wrong in WRONG_STATUSES {
            if frame.contains(wrong) {
                self.statuses.insert(wrong.to_owned());
            }
        }
        frame
    }

    /// How often the TUI has logged `message`.
    fn logged(&self, message: &str) -> usize {
        self.logs().matches(message).count()
    }

    fn wait<T>(&mut self, what: &str, probe: impl FnMut(&mut Self) -> Option<T>) -> T {
        self.try_wait(what, probe)
            .unwrap_or_else(|failure| panic!("{failure}"))
    }

    fn try_wait<T>(
        &mut self,
        what: &str,
        mut probe: impl FnMut(&mut Self) -> Option<T>,
    ) -> Result<T, String> {
        let deadline = Instant::now() + STEP_DEADLINE;
        loop {
            if let Some(value) = probe(self) {
                return Ok(value);
            }
            let exited = self.child.try_wait().expect("poll the TUI");
            if exited.is_some() || Instant::now() >= deadline {
                let (frame, logs) = (self.frame(), self.logs());
                return Err(format!(
                    "no {what} (TUI exit: {exited:?}, daemons: {:?}, roster error: {:?}); \
                     frame:\n{frame}\n{logs}",
                    self.daemons(),
                    self.roster_error
                ));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn logs(&self) -> String {
        let dir = self.runtime.with_file_name("state").join("thegn/logs");
        ["thegn.log", "thegn-daemon.log"]
            .map(|name| std::fs::read_to_string(dir.join(name)).unwrap_or_default())
            .join("--- daemon log\n")
    }

    /// Ids of the live daemon sessions that have an attached client, read over
    /// the daemon's socket. A CLI per poll would also open the state database,
    /// contending with the processes under test.
    fn attached_sessions(&mut self) -> Vec<String> {
        let rows = match self.rt.block_on(self.client.sessions()) {
            Ok(rows) => {
                self.roster_error = None;
                rows
            }
            Err(error) => {
                self.roster_error = Some(format!("{error:#}"));
                Vec::new()
            }
        };
        let mut ids: Vec<String> = rows
            .into_iter()
            .filter(|row| row.exited_at_ms.is_none() && row.attached_clients > 0)
            .map(|row| row.id)
            .collect();
        ids.sort();
        ids
    }

    /// Pids of the daemons serving this test's private runtime directory.
    #[expect(
        clippy::disallowed_methods,
        reason = "process test owns and reaps the ps child"
    )]
    fn daemons(&self) -> Vec<u32> {
        let output = Command::new("ps")
            .args(["-axww", "-o", "pid=,stat=,args="])
            .output()
            .expect("list processes");
        let runtime = self.runtime.display().to_string();
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                let mut words = line.split_whitespace();
                let pid = words.next()?.parse().ok()?;
                let zombie = words.next()?.starts_with('Z');
                let daemon = line.contains(" daemon --socket ") && line.contains(&runtime);
                (daemon && !zombie).then_some(pid)
            })
            .collect()
    }
}

fn sigkill(pid: u32) {
    // SAFETY: plain signal send; `pid` is this test's own daemon.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
}

impl Drop for App {
    fn drop(&mut self) {
        let _killed = self.child.kill();
        let _status = self.child.wait();
        for pid in self.daemons() {
            sigkill(pid);
        }
    }
}

/// Bring up a tab with two daemon panes; returns its settled session ids.
fn open_split(app: &mut App) -> Result<Vec<String>, String> {
    // A fresh session shows the start page and opens no shell until a key press.
    let mut pressed = false;
    app.try_wait("first daemon pane", |app| {
        let start_page = app.frame().contains("command palette");
        if !app.attached_sessions().is_empty() {
            return Some(());
        }
        if start_page && !pressed {
            app.send(b"\r");
            pressed = true;
        }
        None
    })?;
    app.send(b"\x1bN"); // Alt-N splits right.
    // First-launch materialization can briefly hold an extra session, so let
    // the roster settle before counting what the outage will take.
    let mut seen = (Vec::new(), Instant::now());
    app.try_wait("settled two-pane tab", |app| {
        let split = has_split(&app.frame());
        let sessions = app.attached_sessions();
        if sessions != seen.0 {
            seen = (sessions, Instant::now());
        }
        (split && seen.0.len() >= 2 && seen.1.elapsed() > SETTLED).then(|| seen.0.clone())
    })
}

#[test]
fn killed_daemon_leaves_both_split_panes_with_fresh_shells_and_one_notice() {
    // Only the setup is retried: a first launch can still lose a race over its
    // state database (a refused open, or SIGBUS in the mapped WAL index) before
    // any daemon is killed, which is not what this tests.
    let mut failures = Vec::new();
    for _ in 0..SETUP_ATTEMPTS {
        // Short, so that the daemon socket fits `sun_path` whatever TMPDIR is.
        let dir = tempfile::Builder::new()
            .prefix("tgor")
            .tempdir_in("/tmp")
            .expect("create short isolated root");
        let root = dir.path().canonicalize().expect("canonical root");
        let mut app = App::start(&root);
        match open_split(&mut app) {
            Ok(before) => return kill_daemon_and_check(&mut app, &before),
            Err(failure) => failures.push(failure),
        }
    }
    panic!("the TUI never opened a split:\n{}", failures.join("\n"));
}

fn kill_daemon_and_check(app: &mut App, before: &[String]) {
    let old = match app.daemons().as_slice() {
        [pid] => *pid,
        other => panic!("expected one daemon before the kill, got {other:?}"),
    };

    let lost = format!("{} sessions", before.len());
    let launched = app.logged(LAUNCHED);
    assert!(launched >= 1, "the first launch is logged:\n{}", app.logs());
    assert_eq!(app.logged(PUBLISHED), 0, "no outage before the kill");
    app.statuses.clear();
    sigkill(old);

    app.wait("the outage notice", |app| {
        app.frame();
        app.statuses.contains(&lost).then_some(())
    });
    let after = app.wait("two fresh shells", |app| {
        app.frame();
        let sessions = app.attached_sessions();
        (sessions.len() >= 2).then_some(sessions)
    });
    assert!(
        after.iter().all(|id| !before.contains(id)),
        "sessions must be fresh: before {before:?}, after {after:?}"
    );
    let daemons = app.daemons();
    assert_eq!(daemons.len(), 1, "exactly one replacement: {daemons:?}");
    assert_ne!(daemons[0], old);
    let frame = app.frame();
    assert!(has_split(&frame), "both leaves stay in place:\n{frame}");
    assert_eq!(
        frame.matches("pane daemon stopped").count(),
        1,
        "one notice:\n{frame}"
    );

    // The focused leaf is a working shell, not a husk.
    app.send(b"echo fresh-$((40+2))\r");
    app.wait("output from the fresh shell", |app| {
        app.frame().contains("fresh-42").then_some(())
    });

    // Over the whole recovery, plus a while for stragglers to show themselves.
    let recovered = Instant::now();
    app.wait("a quiet second", |app| {
        app.frame();
        (recovered.elapsed() > SETTLED).then_some(())
    });
    assert_eq!(
        app.statuses,
        BTreeSet::from([lost]),
        "every status frame named the same loss"
    );
    assert_eq!(app.logged(PUBLISHED), 1, "one status:\n{}", app.logs());
    assert_eq!(
        app.logged(LAUNCHED) - launched,
        1,
        "one launch, losers included:\n{}",
        app.logs()
    );
}

/// Two side-by-side pane boxes (ASCII borders under `LANG=C`).
fn has_split(frame: &str) -> bool {
    frame.lines().any(|line| line.contains("--++--"))
}
