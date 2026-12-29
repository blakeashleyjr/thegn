//! The terminal UI attached to a saved direct peer (`thegn --connect
//! peer:NAME`) through a network outage and a server restart (THE-4630).
//!
//! Everything here is the real binary: `thegn serve --iroh-direct` with its own
//! state directory, `thegn pair direct new|redeem`, and the compositor in a PTY
//! with a second state directory. The server and the client share nothing but
//! UDP. The server listens on the fixed `[serve.iroh] bind` address that the
//! profile was redeemed with, so the same profile has to work after a restart.
//!
//! The outage test runs in a private network namespace, because nothing less
//! cuts the link: Iroh tells both peers about every address they have, so a
//! proxy that drops packets is simply bypassed. It takes the namespace's
//! loopback interface down. It waits two real minutes (the timers live in the
//! child processes, so no paused clock can reach them) and is `#[ignore]`d.
//!
//! Needs THE-4601 and THE-4606 (the Iroh feature and its fixed address), and
//! THE-4602 and THE-4603 (panes outlive an outage).
//!
//! ```text
//! cargo test -p thegn-host --features iroh --test remote_tui_outage_process -- --ignored
//! ```
#![cfg(all(target_os = "linux", feature = "iroh"))]

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, UdpSocket};
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use thegn_core::testenv::state_env_all;
use thegn_host::emulator::{AlacrittyEmulator, PaneEmulator};
use thegn_svc::control::SessionInfo;

const ROWS: u16 = 50;
const COLS: u16 = 160;
const STEP_TIMEOUT: Duration = Duration::from_secs(45);
/// The outage the issue asks for.
const OUTAGE: Duration = Duration::from_secs(120);
/// How long the client may take to come back once the link or the server does:
/// above the longest reconnect delay (30 s) plus one dial.
const RECOVERY: Duration = Duration::from_secs(75);
const PEER: &str = "laptop";
const INSTANCE: &str = "dev 00000000-0000-5000-8000-000000000001\n";
/// Set for the copy of this test binary that runs inside the private namespace,
/// to the pid and network namespace of the process that started it. See
/// [`in_private_network`].
const IN_NETNS: &str = "THEGN_TEST_OUTAGE_NETNS";

fn sleep_poll() {
    thread::sleep(Duration::from_millis(100));
}

/// One machine: a private home, state and runtime directory.
struct Machine {
    root: tempfile::TempDir,
}

impl Machine {
    fn new(prefix: &str) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in("/tmp")
            .expect("create short isolated machine root");
        let runtime = root.path().join("runtime");
        std::fs::create_dir(&runtime).expect("create runtime directory");
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700))
            .expect("restrict runtime directory");
        // Every root has to say which instance owns it before a debug build
        // agrees to use it.
        for owned in ["state/thegn", ".config/thegn", ".thegn"] {
            let owned = root.path().join(owned);
            std::fs::create_dir_all(&owned).expect("create instance root");
            std::fs::write(owned.join("instance"), INSTANCE).expect("mark instance root");
        }
        let machine = Self { root };
        // Create the database here, not in the first child: on a fresh state
        // directory two of that child's threads create it at once, and losing
        // that race ends `serve` with "contains tables but has schema version 0".
        drop(thegn_core::db::Db::open_at(&machine.db()).expect("create the state database"));
        machine
    }

    fn path(&self) -> &Path {
        self.root.path()
    }

    fn env(&self) -> Vec<(String, std::ffi::OsString)> {
        let mut env: Vec<(String, std::ffi::OsString)> = state_env_all(self.path())
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value.into_os_string()))
            .collect();
        for (key, value) in [
            ("THEGN_CHANNEL", "dev"),
            ("THEGN_INSTANCE", "dev"),
            ("THEGN_SANDBOX_ENABLED", "0"),
            ("THEGN_SKIP_ONBOARDING", "1"),
            ("SHELL", "/bin/sh"),
            ("TERM", "xterm-256color"),
            ("LANG", "C"),
            ("LC_ALL", "C"),
        ] {
            env.push((key.to_owned(), value.into()));
        }
        env.push(("XDG_RUNTIME_DIR".into(), self.path().join("runtime").into()));
        env.push(("THEGN_DIR".into(), self.path().join(".thegn").into()));
        env.push(("TMPDIR".into(), self.path().into()));
        // Both are needed by a child whose environment is cleared: PATH for the
        // shells, NEXTEST for the guard that keeps tests off real state.
        for key in ["PATH", "NEXTEST"] {
            if let Some(value) = std::env::var_os(key) {
                env.push((key.to_owned(), value));
            }
        }
        env
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_thegn"));
        command
            .env_clear()
            .envs(self.env())
            .current_dir(self.path())
            .stdin(Stdio::null());
        command
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "process test owns and reaps the CLI child"
    )]
    fn run(&self, args: &[&str]) -> Result<String, String> {
        let output = self
            .command()
            .args(args)
            .output()
            .expect("run isolated thegn CLI");
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        if output.status.success() {
            Ok(stdout)
        } else {
            Err(format!(
                "`thegn {}`: {}\n{stdout}{}",
                args.join(" "),
                output.status,
                String::from_utf8_lossy(&output.stderr)
            ))
        }
    }

    /// Provision the client's Iroh key the way a machine without an OS keyring
    /// has to: `pair direct redeem` creates one itself only where a keyring
    /// answers "no such entry".
    fn provision_client_key(&self) {
        let mut child = self
            .command()
            .args(["secret", "set", &format!("iroh-client-{PEER}")])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn `thegn secret set`");
        let key = "5a".repeat(32);
        child
            .stdin
            .take()
            .expect("`secret set` stdin is piped")
            .write_all(key.as_bytes())
            .expect("send the client key");
        #[expect(
            clippy::disallowed_methods,
            reason = "process test reaps the CLI child it spawned"
        )]
        let status = child.wait().expect("reap `thegn secret set`");
        assert!(status.success(), "`thegn secret set`: {status}");
    }

    fn must_run(&self, args: &[&str]) -> String {
        self.run(args).unwrap_or_else(|error| panic!("{error}"))
    }

    fn db(&self) -> PathBuf {
        self.path().join("state/thegn/thegn.db")
    }
}

/// A session row of the server's own roster.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Live {
    id: String,
    pid: Option<u32>,
}

struct Server {
    machine: Machine,
    child: Option<Child>,
    reader: Option<thread::JoinHandle<()>>,
    endpoint_id: String,
    /// The configured `[serve.iroh] bind`.
    bind: SocketAddr,
}

impl Server {
    fn start() -> Self {
        let machine = Machine::new("tgsrv");
        // The port is free again once this socket drops, and `serve` fails
        // loudly if something else takes it first.
        let bind = UdpSocket::bind("127.0.0.1:0")
            .and_then(|socket| socket.local_addr())
            .expect("choose a UDP port");
        std::fs::write(
            machine.path().join(".config/thegn/config.toml"),
            format!("[serve.iroh]\nbind = \"{bind}\"\n"),
        )
        .expect("write the server config");
        let mut server = Self {
            machine,
            child: None,
            reader: None,
            endpoint_id: String::new(),
            bind,
        };
        server.launch();
        server
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(self.machine.path().join("serve.stderr")).unwrap_or_default()
    }

    /// Start `serve`, learn the Iroh identity it announces and check that it
    /// listens on the configured address.
    fn launch(&mut self) {
        let stderr = std::fs::File::create(self.machine.path().join("serve.stderr"))
            .expect("create serve stderr file");
        let mut child = self
            .machine
            .command()
            .args([
                "serve",
                "--bind",
                "127.0.0.1:0",
                "--iroh-direct",
                "--no-pair-url",
            ])
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()
            .expect("spawn thegn serve");
        let stdout = child.stdout.take().expect("serve stdout is piped");
        self.child = Some(child);
        let (tx, rx) = mpsc::channel();
        self.reader = Some(
            thread::Builder::new()
                .name("thegn-t-srvout".into())
                .spawn(move || {
                    let mut listening = true;
                    // Keep draining after the receiver is gone, so serve never
                    // blocks on a full stdout pipe.
                    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                        listening = listening && tx.send(line).is_ok();
                    }
                })
                .expect("start serve stdout reader"),
        );
        let deadline = Instant::now() + STEP_TIMEOUT;
        let mut id = None;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let line = rx.recv_timeout(left).unwrap_or_else(|error| {
                panic!("serve announces its Iroh peer: {error}\n{}", self.stderr())
            });
            if let Some(peer) = line.strip_prefix("direct Iroh control peer: ") {
                id = Some(peer.trim().to_owned());
            } else if let Some(address) = line.trim_start().strip_prefix("direct address: ") {
                let address: SocketAddr = address.trim().parse().expect("direct address");
                assert_eq!(address, self.bind, "serve uses `[serve.iroh] bind`");
                self.endpoint_id = id.expect("the peer id precedes its addresses");
                return;
            }
        }
    }

    /// The live sessions. A failed command or an unreadable reply is an error,
    /// never an empty roster.
    fn roster(&self) -> Result<Vec<SessionInfo>, String> {
        let stdout = self
            .machine
            .run(&["session", "list", "--json", "--live"])?;
        serde_json::from_str(&stdout).map_err(|error| format!("session roster: {error}\n{stdout}"))
    }

    fn live(&self) -> Result<BTreeSet<Live>, String> {
        let roster = self.roster()?;
        Ok(roster
            .into_iter()
            .map(|row| Live {
                id: row.id,
                pid: row.pid,
            })
            .collect())
    }

    fn snapshot(&self, id: &str) -> Result<String, String> {
        self.machine.run(&["session", "snapshot", "--text", id])
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "process test stops and reaps the serve child it spawned"
    )]
    fn stop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        // SAFETY: the pid is the live, unreaped child owned by this guard.
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(10);
        while matches!(child.try_wait(), Ok(None)) {
            if Instant::now() >= deadline {
                let _killed = child.kill();
                let _status = child.wait();
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        if let Some(reader) = self.reader.take() {
            let _joined = reader.join();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The compositor in a PTY, with its screen parsed as a terminal would.
struct Tui {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    output: Arc<Mutex<Vec<u8>>>,
    emulator: AlacrittyEmulator,
    _master: Box<dyn portable_pty::MasterPty + Send>,
}

impl Tui {
    fn start(client: &Machine, cwd: &Path) -> Self {
        let pair = portable_pty::native_pty_system()
            .openpty(portable_pty::PtySize {
                rows: ROWS,
                cols: COLS,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open TUI PTY");
        let mut command = portable_pty::CommandBuilder::new(env!("CARGO_BIN_EXE_thegn"));
        command.args(["--connect", &format!("peer:{PEER}")]);
        command.cwd(cwd);
        command.env_clear();
        for (key, value) in client.env() {
            command.env(key, value);
        }
        let child = pair.slave.spawn_command(command).expect("spawn the TUI");
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().expect("clone PTY reader");
        let writer = pair.master.take_writer().expect("open PTY writer");
        let output = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&output);
        // Detached: it ends when the PTY closes, which the drop below causes.
        thread::Builder::new()
            .name("thegn-t-tuiout".into())
            .spawn(move || {
                let mut buffer = [0_u8; 8192];
                while let Ok(count) = reader.read(&mut buffer) {
                    if count == 0 {
                        break;
                    }
                    sink.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .extend_from_slice(&buffer[..count]);
                }
            })
            .expect("start PTY reader");
        Self {
            child,
            writer,
            output,
            emulator: AlacrittyEmulator::new(ROWS, COLS, 0),
            _master: pair.master,
        }
    }

    fn send(&mut self, keys: &[u8]) {
        self.writer.write_all(keys).expect("send keys to the TUI");
        self.writer.flush().expect("flush TUI keys");
    }

    fn frame(&mut self) -> String {
        let bytes =
            std::mem::take(&mut *self.output.lock().unwrap_or_else(PoisonError::into_inner));
        self.emulator.advance(&bytes);
        self.emulator
            .grid_snapshot()
            .unwrap_or_default()
            .into_iter()
            .map(|row| row.into_iter().map(|cell| cell.text).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn assert_running(&mut self, during: &str) {
        let status = self.child.try_wait().expect("poll the TUI");
        assert!(
            status.is_none(),
            "the TUI exited {during}: {status:?}\n{}",
            self.frame()
        );
    }
}

impl Drop for Tui {
    fn drop(&mut self) {
        let _killed = self.child.kill();
        let _status = self.child.wait();
    }
}

/// The persisted pane tree of every tab, with each pane id replaced by the
/// server session it shows.
fn layout(client: &Machine) -> Vec<serde_json::Value> {
    fn name(id: &mut serde_json::Value, sessions: &serde_json::Value) {
        if let Some(session) = sessions.get(id.to_string()) {
            *id = session["session"].clone();
        }
    }
    fn walk(tree: &mut serde_json::Value, sessions: &serde_json::Value) {
        match tree {
            serde_json::Value::Array(items) => items.iter_mut().for_each(|t| walk(t, sessions)),
            serde_json::Value::Object(map) => {
                for (key, value) in map {
                    match (key.as_str(), value) {
                        ("Leaf", id) => name(id, sessions),
                        ("panes", serde_json::Value::Array(ids)) => {
                            ids.iter_mut().for_each(|id| name(id, sessions));
                        }
                        (_, value) => walk(value, sessions),
                    }
                }
            }
            _ => {}
        }
    }
    let db = rusqlite::Connection::open_with_flags(
        client.db(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open the client database");
    let mut rows = db
        .prepare(
            "SELECT pane_tree, COALESCE(pane_sessions, '') FROM group_tabs
             ORDER BY session_name, group_name, ordinal",
        )
        .expect("read the persisted layout");
    rows.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })
    .expect("query the persisted layout")
    .map(|row| {
        let (tree, sessions) = row.expect("layout row");
        let mut tree = serde_json::from_str(&tree).expect("pane tree is JSON");
        let sessions = serde_json::from_str(&sessions).unwrap_or_default();
        walk(&mut tree, &sessions);
        tree
    })
    .collect()
}

/// `layout` with every session name blanked: the arrangement alone.
fn shape(layout: &[serde_json::Value], sessions: &BTreeSet<Live>) -> String {
    let mut text = serde_json::Value::from(layout.to_vec()).to_string();
    for session in sessions {
        text = text.replace(&session.id, "*");
    }
    text
}

/// The server, the client and the link between them, with three panes open.
struct Rig {
    // Dropped in this order: the TUI goes before the server it talks to.
    tui: Tui,
    client: Machine,
    server: Server,
    sessions: BTreeSet<Live>,
    layout: Vec<serde_json::Value>,
    profile: Vec<u8>,
}

impl Rig {
    /// Serve, redeem, connect, and split until three remote shells are open.
    fn start() -> Self {
        let server = Server::start();
        let client = Machine::new("tgcli");
        let invitation = server.machine.path().join("invite.json");
        let invitation = invitation.to_str().expect("UTF-8 temporary path");
        let address = server.bind.to_string();
        server.machine.must_run(&[
            "pair",
            "direct",
            "new",
            "--endpoint-id",
            &server.endpoint_id,
            "--address",
            &address,
            "--scope",
            "read,write",
            "--out",
            invitation,
        ]);
        client.provision_client_key();
        client.must_run(&[
            "pair",
            "direct",
            "redeem",
            PEER,
            "--invitation-file",
            invitation,
        ]);
        let profile = std::fs::read(profile_path(&client)).expect("redeem saves the profile");
        // Panes open in this directory on the server, so it is under neither
        // machine's private state.
        let work = client.path().join("work");
        std::fs::create_dir(&work).expect("create the working directory");

        let tui = Tui::start(&client, &work);
        let mut rig = Self {
            tui,
            client,
            server,
            sessions: BTreeSet::new(),
            layout: Vec::new(),
            profile,
        };
        rig.wait("the first frame", STEP_TIMEOUT, |rig| {
            Ok(rig.tui.frame().contains("command palette"))
        });
        rig.tui.send(b"\r"); // the start page opens its shell on a key press
        rig.wait_for_panes(1);
        rig.tui.send(b"\x1bn"); // Alt+n: split down
        rig.wait_for_panes(2);
        rig.tui.send(b"\x1bN"); // Alt+Shift+n: split right
        rig.wait_for_panes(3);
        rig.sessions = rig.server.live().expect("read the session roster");
        rig.layout = layout(&rig.client);
        assert!(
            serde_json::Value::from(rig.layout.clone())
                .to_string()
                .contains("Split"),
            "the three panes include a split: {:?}",
            rig.layout
        );
        rig
    }

    /// Poll until `done` says yes. A poll that fails is not an answer: it is
    /// tried again, and named if the time runs out on it.
    fn wait(
        &mut self,
        what: &str,
        limit: Duration,
        mut done: impl FnMut(&mut Self) -> Result<bool, String>,
    ) {
        let deadline = Instant::now() + limit;
        loop {
            let last = done(self);
            if last == Ok(true) {
                return;
            }
            self.tui.assert_running(what);
            if Instant::now() >= deadline {
                panic!(
                    "not within {limit:?}: {what} (last poll: {last:?})\n{}",
                    self.describe()
                );
            }
            sleep_poll();
        }
    }

    /// Whether the server lists exactly the original three sessions and
    /// `clients` holds for the client count of each one.
    fn originals(&self, clients: fn(u32) -> bool) -> Result<bool, String> {
        let roster = self.server.roster()?;
        let listed: BTreeSet<&str> = roster.iter().map(|row| row.id.as_str()).collect();
        let original: BTreeSet<&str> = self.sessions.iter().map(|s| s.id.as_str()).collect();
        Ok(listed == original && roster.iter().all(|row| clients(row.attached_clients)))
    }

    /// `count` shells run on the server and the client has saved a layout that
    /// names exactly those.
    fn wait_for_panes(&mut self, count: usize) {
        self.wait(&format!("{count} remote panes"), STEP_TIMEOUT, |rig| {
            let live = rig.server.live()?;
            Ok(live.len() == count && rig.shows(&live))
        });
    }

    fn shows(&self, sessions: &BTreeSet<Live>) -> bool {
        let layout = serde_json::Value::from(layout(&self.client)).to_string();
        sessions.iter().all(|session| layout.contains(&session.id))
    }

    /// Type a shell line into the focused pane.
    fn type_line(&mut self, line: &str) {
        self.tui.send(format!("{line}\r").as_bytes());
    }

    /// The live sessions whose screen shows `text`.
    fn showing(&self, text: &str) -> Result<Vec<Live>, String> {
        let mut showing = Vec::new();
        for session in self.server.live()? {
            if self.server.snapshot(&session.id)?.contains(text) {
                showing.push(session);
            }
        }
        Ok(showing)
    }

    /// Type into each of the three panes and see the answer both in one server
    /// session and on the client's screen. The focus starts in the last pane
    /// opened, at the bottom right.
    fn assert_every_pane_answers(&mut self, sessions: &BTreeSet<Live>) {
        // Stay; Ctrl+Left to the bottom left; Ctrl+Up to the top.
        const MOVES: [&[u8]; 3] = [b"", b"\x1b[1;5D", b"\x1b[1;5A"];
        let mut answered = BTreeSet::new();
        for (pane, keys) in MOVES.into_iter().enumerate() {
            self.tui.send(keys);
            // The typed line does not contain the marker; only its output does.
            self.type_line(&format!("echo pane_$((70+{pane}))_ready"));
            let marker = format!("pane_{}_ready", 70 + pane);
            let mut shells = Vec::new();
            self.wait(&format!("one pane answers {marker}"), STEP_TIMEOUT, |rig| {
                shells = rig.showing(&marker)?;
                Ok(shells.len() == 1 && rig.tui.frame().contains(&marker))
            });
            answered.extend(shells);
        }
        assert_eq!(&answered, sessions, "each pane shows its own session");
    }

    fn assert_profile_unchanged(&self) {
        assert_eq!(
            std::fs::read(profile_path(&self.client)).expect("the profile is still there"),
            self.profile,
            "the client keeps using the profile it redeemed"
        );
    }

    fn describe(&mut self) -> String {
        let frame = self.tui.frame();
        let log = std::fs::read_to_string(self.client.path().join("state/thegn/logs/thegn.log"))
            .unwrap_or_default();
        let tail: Vec<&str> = log.lines().rev().take(40).collect();
        format!(
            "sessions at the start: {:?}\nserver sessions now: {:?}\nlayout at the start: {:?}\n\
             layout now: {:?}\nscreen:\n{frame}\nclient log (newest first):\n{}\nserve stderr:\n{}",
            self.sessions,
            self.server.live(),
            self.layout,
            layout(&self.client),
            tail.join("\n"),
            self.server.stderr(),
        )
    }
}

fn profile_path(client: &Machine) -> PathBuf {
    client
        .path()
        .join(format!("state/thegn/direct-peers/{PEER}.json"))
}

/// Read the flags of this network namespace's loopback interface, or set them.
fn loopback_flags(set: Option<libc::c_short>) -> libc::c_short {
    // SAFETY: a plain socket(2) call; the descriptor is checked and owned below.
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    assert!(
        fd >= 0,
        "open a control socket: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: `fd` was just opened and nothing else owns it.
    let socket = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    // SAFETY: `ifreq` is plain data for which all-zero bytes are valid.
    let mut request: libc::ifreq = unsafe { std::mem::zeroed() };
    for (to, from) in request.ifr_name.iter_mut().zip(b"lo") {
        *to = *from as libc::c_char;
    }
    let operation = match set {
        Some(flags) => {
            request.ifr_ifru.ifru_flags = flags;
            libc::SIOCSIFFLAGS
        }
        None => libc::SIOCGIFFLAGS,
    };
    // SAFETY: the kernel reads and writes one initialized `ifreq` that outlives
    // the call.
    let done = unsafe { libc::ioctl(socket.as_raw_fd(), operation as _, &mut request) };
    assert_eq!(
        done,
        0,
        "loopback flags {set:?}: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: both requests leave the flags member of the union initialized.
    unsafe { request.ifr_ifru.ifru_flags }
}

/// Take the namespace's only interface up or down. Only for a process that
/// [`in_private_network`] has vouched for.
fn set_loopback(up: bool) {
    loopback_flags(Some(if up { libc::IFF_UP as libc::c_short } else { 0 }));
}

fn network_namespace() -> String {
    std::fs::read_link("/proc/self/ns/net")
        .expect("read this process's network namespace")
        .to_string_lossy()
        .into_owned()
}

/// Whether [`rerun_in_private_network`] started this process in a namespace of
/// its own. The variable alone proves nothing, because it can be inherited: it
/// has to name our direct parent (`unshare` execs, so it adds no process) and a
/// namespace that we are not in. Otherwise the caller must make a new one.
fn in_private_network() -> bool {
    let Ok(origin) = std::env::var(IN_NETNS) else {
        return false;
    };
    let parent = std::os::unix::process::parent_id().to_string();
    let Some((pid, namespace)) = origin.split_once(' ') else {
        return false;
    };
    if pid != parent {
        return false;
    }
    assert_ne!(
        network_namespace(),
        namespace,
        "unshare(1) left this process in the invoking network namespace"
    );
    assert_eq!(
        loopback_flags(None) & libc::IFF_UP as libc::c_short,
        0,
        "the loopback interface of a new network namespace starts down"
    );
    true
}

/// Run the named test of this binary again in a private network namespace.
/// A machine that refuses one fails the test: skipping would report an outage
/// that never happened.
#[expect(
    clippy::disallowed_methods,
    reason = "process test waits for the namespaced copy of itself"
)]
fn rerun_in_private_network(test: &str) {
    let status = Command::new("unshare")
        .args(["--user", "--map-root-user", "--net", "--"])
        .arg(std::env::current_exe().expect("path of this test binary"))
        .args(["--exact", test, "--include-ignored", "--nocapture"])
        .env(
            IN_NETNS,
            format!("{} {}", std::process::id(), network_namespace()),
        )
        .status()
        .expect("run unshare(1)");
    assert!(
        status.success(),
        "`{test}` in a private user and network namespace: {status}"
    );
}

/// Stop the server, start it again, and check that it keeps its endpoint ID and
/// address and that the client comes back on its own: same profile, same
/// arrangement of panes, three new shells that work, and a message that says
/// the old ones are gone.
fn restart_the_server(rig: &mut Rig) {
    let before = shape(&rig.layout, &rig.sessions);
    let endpoint_id = rig.server.endpoint_id.clone();
    rig.server.stop();
    rig.server.launch(); // also checks the address it announces
    assert_eq!(
        rig.server.endpoint_id, endpoint_id,
        "serve keeps its endpoint ID"
    );

    let old: BTreeSet<String> = rig.sessions.iter().map(|s| s.id.clone()).collect();
    let mut reported = false;
    rig.wait(
        "three new sessions shown, and the loss of the old ones reported",
        RECOVERY,
        |rig| {
            reported |= rig.tui.frame().contains("Session died with the daemon");
            let roster = rig.server.roster()?;
            Ok(reported
                && roster.len() == 3
                && roster
                    .iter()
                    .all(|row| !old.contains(&row.id) && row.attached_clients > 0)
                && rig.shows(&rig.server.live()?))
        },
    );
    let live = rig.server.live().expect("read the session roster");
    assert_eq!(
        shape(&layout(&rig.client), &live),
        before,
        "the panes keep their arrangement\n{}",
        rig.describe()
    );
    rig.assert_every_pane_answers(&live);
    rig.assert_profile_unchanged();
}

#[test]
fn a_restarted_server_gets_the_same_panes_back() {
    let mut rig = Rig::start();
    restart_the_server(&mut rig);
}

#[test]
#[ignore = "holds the link down for two real minutes"]
fn a_two_minute_outage_keeps_sessions_and_layout() {
    if !in_private_network() {
        rerun_in_private_network("a_two_minute_outage_keeps_sessions_and_layout");
        return;
    }
    set_loopback(true);
    let mut rig = Rig::start();
    // A shell variable is state that only the original process has.
    rig.type_line("MARK=before_$((40+2)); echo $MARK");
    rig.wait("the marker is set", STEP_TIMEOUT, |rig| {
        Ok(rig.showing("before_42")?.len() == 1)
    });
    rig.wait("each pane is attached to its session", STEP_TIMEOUT, |rig| {
        rig.originals(|clients| clients > 0)
    });

    set_loopback(false);
    let restored = Instant::now() + OUTAGE;
    while Instant::now() < restored {
        rig.tui.assert_running("during the outage");
        thread::sleep(Duration::from_secs(1));
    }
    // The roster comes over the server's own Unix socket, so it has to answer.
    assert_eq!(
        rig.originals(|clients| clients == 0),
        Ok(true),
        "the server keeps the three sessions and saw every client go\n{}",
        rig.describe()
    );
    set_loopback(true);

    rig.wait("each pane attached to its session again", RECOVERY, |rig| {
        rig.originals(|clients| clients > 0)
    });
    assert_eq!(
        rig.server.live().as_ref(),
        Ok(&rig.sessions),
        "same sessions and shells"
    );
    assert!(
        layout(&rig.client) == rig.layout,
        "the layout is unchanged\n{}",
        rig.describe()
    );
    rig.type_line("echo after_$MARK");
    rig.wait("the original shell answers", STEP_TIMEOUT, |rig| {
        Ok(rig.showing("after_before_42")?.len() == 1)
    });
    rig.assert_profile_unchanged();

    restart_the_server(&mut rig);
}
