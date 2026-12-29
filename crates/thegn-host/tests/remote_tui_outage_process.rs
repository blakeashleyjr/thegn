//! The terminal UI attached to a saved direct peer (`thegn --connect
//! peer:NAME`) through a network outage and a server restart (THE-4630).
//!
//! Everything here is the real binary: `thegn serve --iroh-direct` with its own
//! state directory, `thegn pair direct new|redeem`, and the compositor in a PTY
//! with a second state directory. The server and the client share nothing but
//! UDP, which passes through [`Forwarder`].
//!
//! - **Why a forwarder.** `serve --iroh-direct` binds a new UDP port each time
//!   it starts, while a saved profile keeps the address from its invitation. The
//!   forwarder holds that address still across the restart, which is the job a
//!   port forward or a relay does on a real network. A profile that points
//!   straight at the server's own port does not survive a restart, and this
//!   test does not claim that it does.
//! - **Why a network namespace for the outage.** Iroh tells both peers about
//!   every address they have, so they move off the forwarder onto a direct
//!   path and dropping packets in the forwarder would cut nothing. The outage
//!   test runs in a private namespace whose only interface is `lo`, and takes
//!   that interface down.
//!
//! The outage test waits two real minutes (the timers live in the child
//! processes, so no paused clock can reach them) and is `#[ignore]`d. It also
//! fails today: a pane stops redialing after about 30 seconds, and the client
//! then closes the split and opens a new shell, although the server kept all
//! three sessions. The assertions state what THE-4630 asks for.
//!
//! ```text
//! cargo test -p thegn-host --features iroh --test remote_tui_outage_process -- --ignored
//! ```
#![cfg(all(target_os = "linux", feature = "iroh"))]

use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, UdpSocket};
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use thegn_core::testenv::state_env_all;
use thegn_host::emulator::{AlacrittyEmulator, PaneEmulator};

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
/// Set in the copy of this test binary that runs inside the private namespace.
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
    pid: Option<u64>,
}

struct Server {
    machine: Machine,
    child: Option<Child>,
    reader: Option<thread::JoinHandle<()>>,
    endpoint_id: String,
    port: u16,
}

impl Server {
    fn start() -> Self {
        let mut server = Self {
            machine: Machine::new("tgsrv"),
            child: None,
            reader: None,
            endpoint_id: String::new(),
            port: 0,
        };
        server.launch();
        server
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(self.machine.path().join("serve.stderr")).unwrap_or_default()
    }

    /// Start `serve` and learn the Iroh identity and UDP port it announces.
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
                if address.is_ipv4() {
                    self.port = address.port();
                    self.endpoint_id = id.expect("the peer id precedes its addresses");
                    return;
                }
            }
        }
    }

    fn rows(&self) -> Vec<serde_json::Value> {
        self.machine
            .run(&["session", "list", "--json", "--live"])
            .ok()
            .and_then(|stdout| serde_json::from_str(&stdout).ok())
            .unwrap_or_default()
    }

    /// Clients attached to a session, over all sessions.
    fn attached(&self) -> u64 {
        self.rows()
            .iter()
            .filter_map(|row| row.get("attached_clients")?.as_u64())
            .sum()
    }

    fn live(&self) -> BTreeSet<Live> {
        self.rows()
            .iter()
            .filter_map(|row| {
                Some(Live {
                    id: row.get("id")?.as_str()?.to_owned(),
                    pid: row.get("pid").and_then(serde_json::Value::as_u64),
                })
            })
            .collect()
    }

    fn snapshot(&self, id: &str) -> String {
        self.machine
            .run(&["session", "snapshot", "--text", id])
            .unwrap_or_default()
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

/// A UDP port forward with a fixed listening address and a movable target.
struct Forwarder {
    addr: SocketAddr,
    target: Arc<Mutex<SocketAddr>>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Forwarder {
    fn start(port: u16) -> Self {
        let front = UdpSocket::bind("127.0.0.1:0").expect("bind forwarder");
        front
            .set_read_timeout(Some(Duration::from_millis(100)))
            .expect("bound forwarder reads");
        let addr = front.local_addr().expect("forwarder address");
        let target = Arc::new(Mutex::new(SocketAddr::from(([127, 0, 0, 1], port))));
        let stop = Arc::new(AtomicBool::new(false));
        let (to, stopping) = (Arc::clone(&target), Arc::clone(&stop));
        let thread = thread::Builder::new()
            .name("thegn-t-udpfwd".into())
            .spawn(move || forward(&front, &to, &stopping))
            .expect("start forwarder");
        Self {
            addr,
            target,
            stop,
            thread: Some(thread),
        }
    }

    fn retarget(&self, port: u16) {
        self.target
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .set_port(port);
    }
}

impl Drop for Forwarder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _joined = thread.join();
        }
    }
}

/// Each client source gets its own upstream socket, like a NAT binding. Send
/// and receive errors are what a lossy link looks like, so they are dropped
/// packets, not failures.
fn forward(front: &UdpSocket, target: &Mutex<SocketAddr>, stop: &Arc<AtomicBool>) {
    let mut upstreams: HashMap<SocketAddr, UdpSocket> = HashMap::new();
    let mut replies = Vec::new();
    let mut buffer = [0_u8; 65_536];
    while !stop.load(Ordering::Acquire) {
        let Ok((count, client)) = front.recv_from(&mut buffer) else {
            continue;
        };
        let upstream = upstreams.entry(client).or_insert_with(|| {
            let upstream = UdpSocket::bind("127.0.0.1:0").expect("bind upstream");
            upstream
                .set_read_timeout(Some(Duration::from_millis(100)))
                .expect("bound upstream reads");
            let (from, to) = (
                upstream.try_clone().expect("clone upstream"),
                front.try_clone().expect("clone forwarder"),
            );
            let stop = Arc::clone(stop);
            replies.push(
                thread::Builder::new()
                    .name("thegn-t-udprep".into())
                    .spawn(move || {
                        let mut buffer = [0_u8; 65_536];
                        while !stop.load(Ordering::Acquire) {
                            if let Ok((count, _)) = from.recv_from(&mut buffer) {
                                let _dropped = to.send_to(&buffer[..count], client);
                            }
                        }
                    })
                    .expect("start forwarder reply thread"),
            );
            upstream
        });
        let to = *target.lock().unwrap_or_else(PoisonError::into_inner);
        let _dropped = upstream.send_to(&buffer[..count], to);
    }
    for reply in replies {
        let _joined = reply.join();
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
    forwarder: Forwarder,
    sessions: BTreeSet<Live>,
    layout: Vec<serde_json::Value>,
    profile: Vec<u8>,
}

impl Rig {
    /// Serve, redeem, connect, and split until three remote shells are open.
    fn start() -> Self {
        let server = Server::start();
        let forwarder = Forwarder::start(server.port);
        let client = Machine::new("tgcli");
        let invitation = server.machine.path().join("invite.json");
        let invitation = invitation.to_str().expect("UTF-8 temporary path");
        let address = forwarder.addr.to_string();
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
            forwarder,
            sessions: BTreeSet::new(),
            layout: Vec::new(),
            profile,
        };
        rig.wait("the first frame", STEP_TIMEOUT, |rig| {
            rig.tui.frame().contains("command palette")
        });
        rig.tui.send(b"\r"); // the start page opens its shell on a key press
        rig.wait_for_panes(1);
        rig.tui.send(b"\x1bn"); // Alt+n: split down
        rig.wait_for_panes(2);
        rig.tui.send(b"\x1bN"); // Alt+Shift+n: split right
        rig.wait_for_panes(3);
        rig.sessions = rig.server.live();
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

    fn wait(&mut self, what: &str, limit: Duration, mut done: impl FnMut(&mut Self) -> bool) {
        let deadline = Instant::now() + limit;
        while !done(self) {
            self.tui.assert_running(what);
            if Instant::now() >= deadline {
                panic!("not within {limit:?}: {what}\n{}", self.describe());
            }
            sleep_poll();
        }
    }

    /// `count` shells run on the server and the client has saved a layout that
    /// names exactly those.
    fn wait_for_panes(&mut self, count: usize) {
        self.wait(&format!("{count} remote panes"), STEP_TIMEOUT, |rig| {
            let live = rig.server.live();
            live.len() == count && rig.shows(&live)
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
    fn showing(&self, text: &str) -> Vec<Live> {
        let live = self.server.live();
        live.into_iter()
            .filter(|session| self.server.snapshot(&session.id).contains(text))
            .collect()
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

/// Take the namespace's only interface up or down.
fn set_loopback(up: bool) {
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
    request.ifr_ifru.ifru_flags = if up { libc::IFF_UP as libc::c_short } else { 0 };
    // SAFETY: the kernel reads one initialized `ifreq` that outlives the call.
    let set = unsafe { libc::ioctl(socket.as_raw_fd(), libc::SIOCSIFFLAGS as _, &request) };
    assert_eq!(
        set,
        0,
        "set loopback up={up}: {}",
        std::io::Error::last_os_error()
    );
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
        .env(IN_NETNS, "1")
        .status()
        .expect("run unshare(1)");
    assert!(
        status.success(),
        "`{test}` in a private user and network namespace: {status}"
    );
}

/// Stop the server, start it again on its new port, and check that the client
/// comes back on its own: same profile, same arrangement of panes, new shells,
/// and a message that says the old ones are gone.
fn restart_the_server(rig: &mut Rig) {
    let before = shape(&rig.layout, &rig.sessions);
    rig.server.stop();
    rig.server.launch();
    rig.forwarder.retarget(rig.server.port);

    let old: BTreeSet<String> = rig.sessions.iter().map(|s| s.id.clone()).collect();
    let mut reported = false;
    rig.wait(
        "three new sessions shown, and the loss of the old ones reported",
        RECOVERY,
        |rig| {
            reported |= rig.tui.frame().contains("Session died with the daemon");
            let live = rig.server.live();
            reported
                && live.len() == 3
                && live.iter().all(|session| !old.contains(&session.id))
                && rig.shows(&live)
        },
    );
    let live = rig.server.live();
    assert_eq!(
        shape(&layout(&rig.client), &live),
        before,
        "the panes keep their arrangement\n{}",
        rig.describe()
    );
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
    if std::env::var_os(IN_NETNS).is_none() {
        rerun_in_private_network("a_two_minute_outage_keeps_sessions_and_layout");
        return;
    }
    set_loopback(true);
    let mut rig = Rig::start();
    // A shell variable is state that only the original process has.
    rig.type_line("MARK=before_$((40+2)); echo $MARK");
    rig.wait("the marker is set", STEP_TIMEOUT, |rig| {
        rig.showing("before_42").len() == 1
    });

    set_loopback(false);
    let restored = Instant::now() + OUTAGE;
    let mut cut = false;
    while Instant::now() < restored {
        rig.tui.assert_running("during the outage");
        cut |= rig.server.attached() == 0;
        thread::sleep(Duration::from_secs(1));
    }
    assert!(cut, "the server saw every client go\n{}", rig.describe());
    assert_eq!(rig.server.live(), rig.sessions, "the sessions outlive it");
    set_loopback(true);

    rig.wait("all three panes attached again", RECOVERY, |rig| {
        rig.server.attached() == 3
    });
    assert_eq!(rig.server.live(), rig.sessions, "same sessions and shells");
    assert!(
        layout(&rig.client) == rig.layout,
        "the layout is unchanged\n{}",
        rig.describe()
    );
    rig.type_line("echo after_$MARK");
    rig.wait("the original shell answers", STEP_TIMEOUT, |rig| {
        rig.showing("after_before_42").len() == 1
    });
    rig.assert_profile_unchanged();

    restart_the_server(&mut rig);
}
