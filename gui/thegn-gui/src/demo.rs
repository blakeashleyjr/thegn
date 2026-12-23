//! `--demo`: a scripted stand-in for the daemon, so the whole UI can be shown
//! anywhere — including the browser before its transport exists.
//!
//! It speaks the same [`NetCmd`] / [`NetEvent`] contract as the live driver:
//! fake worktrees and sessions, and per attached pane a [`Script`] that
//! produces ANSI output on its own clock (a cargo build, an agent typing, a
//! `top`-style dashboard redrawn in place, a log tail, an interactive shell
//! that echoes). Scripts are pure step functions, so they are unit-tested
//! without timers; only the driver loop sleeps, and only while a pane is
//! attached to a streaming script — an idle demo wakes nothing.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use futures::channel::{mpsc, oneshot};
use futures::future::{self, Either};
use thegn_client::SessionInfo;
use thegn_proto::control_dto::WorktreeInfo;
use thegn_proto::control_dto::{
    GitDiffFileBody, GitDiffHunk, GitDiffLine, GitDiffLineKind, GitDiffReply, GitSyncOp,
};

use crate::net::{
    CiRun, ConnState, DaemonFeatures, GitFile, NetCmd, NetEvent, NetSink, OpenKind, PaneId,
    PaneStatus, PaneTerm, PanelData, PanelErr, PrInfo, Publisher, StatusSummary, Topic, ViewBody,
};
use crate::platform::{sleep, spawn};

pub mod bindings;
mod git;
mod launch;
pub mod notifications;
pub mod review;
mod session_actions;
mod sidebar;
pub mod widgets;
pub use sidebar::detail as sidebar_detail;

const HOME: &str = "/home/demo/code";

/// The fake worktrees.
pub fn worktrees() -> Vec<WorktreeInfo> {
    let wt = |repo: &str, dir: &str, branch: &str, at: i64| WorktreeInfo {
        id: format!("wt_{:016x}", at as u64),
        path: format!("{HOME}/{repo}/{dir}"),
        branch: branch.to_string(),
        repo_root: format!("{HOME}/{repo}"),
        location: String::new(),
        created_at: at,
    };
    vec![
        wt("thegn", "main", "main", 1_760_000_000),
        wt("thegn", "merry-stream", "tg/merry-stream", 1_760_100_000),
        wt("thegn", "quiet-river", "tg/quiet-river", 1_760_200_000),
        wt("muse", "main", "main", 1_760_000_500),
        wt("muse", "agent-session", "feat/agent-session", 1_760_300_000),
    ]
}

/// The fake sessions: `(id, worktree dir, program, script)`.
const SESSIONS: &[(&str, &str, &str)] = &[
    ("build-7f3a", "thegn/merry-stream", "cargo"),
    ("agent-2c91", "thegn/merry-stream", "claude"),
    ("top-a1b2", "thegn/main", "btop"),
    ("logs-55e0", "thegn/quiet-river", "tail"),
    ("shell-0001", "muse/agent-session", "zsh"),
    ("test-9d0c", "muse/main", "cargo"),
];

/// The fake session roster.
pub fn sessions() -> Vec<SessionInfo> {
    SESSIONS
        .iter()
        .map(|(id, dir, program)| SessionInfo {
            id: (*id).to_string(),
            worktree: Some(format!("{HOME}/{dir}")),
            program: (*program).to_string(),
            cwd: Some(format!("{HOME}/{dir}")),
            rows: 30,
            cols: 100,
            attached_clients: 0,
            exited_at_ms: (*id == "test-9d0c").then_some(1_760_400_000_000),
            exit_code: (*id == "test-9d0c").then_some(0),
        })
        .collect()
}

/// Tiny deterministic PRNG (xorshift) so demo output is reproducible.
#[derive(Clone, Debug)]
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// A scripted output source for one pane.
pub trait Script {
    /// Bytes to show on attach (the "snapshot").
    fn start(&mut self) -> Vec<u8>;
    /// The next chunk and the delay before the following one; `None` when
    /// the script has nothing more to say (it then sleeps until input).
    fn step(&mut self) -> Option<(Vec<u8>, Duration)>;
    /// Input typed into an interactive demo pane; returns the echo.
    fn input(&mut self, _bytes: &[u8]) -> Vec<u8> {
        Vec::new()
    }
    /// The terminal geometry changed while the pane was attached.
    fn resize(&mut self, _rows: u16, _cols: u16) -> Vec<u8> {
        Vec::new()
    }
    /// Whether the last input ended this scripted program.
    fn exited(&self) -> bool {
        false
    }
}

const CRATES: &[&str] = &[
    "proc-macro2",
    "unicode-ident",
    "quote",
    "syn",
    "serde_derive",
    "serde",
    "libc",
    "cfg-if",
    "memchr",
    "bitflags",
    "log",
    "smallvec",
    "bytes",
    "tokio-macros",
    "mio",
    "socket2",
    "tokio",
    "futures-core",
    "futures-util",
    "wgpu-types",
    "naga",
    "wgpu-hal",
    "wgpu-core",
    "cosmic-text",
    "swash",
    "winit",
    "alacritty_terminal",
    "thegn-proto",
    "thegn-ui-core",
    "thegn-term",
    "thegn-client",
    "thegn-gfx",
    "thegn-gui",
];

/// A looping `cargo build`.
struct Build {
    i: usize,
    rng: Rng,
}
impl Script for Build {
    fn start(&mut self) -> Vec<u8> {
        b"\x1b[1;32m$\x1b[0m cargo build --release\r\n".to_vec()
    }
    fn step(&mut self) -> Option<(Vec<u8>, Duration)> {
        if self.i < CRATES.len() {
            let c = CRATES[self.i];
            self.i += 1;
            let v = format!("0.{}.{}", self.rng.below(30), self.rng.below(12));
            let line = format!("\x1b[1;32m   Compiling\x1b[0m {c} v{v}\r\n");
            Some((
                line.into_bytes(),
                Duration::from_millis(40 + self.rng.below(160)),
            ))
        } else {
            self.i = 0;
            let t = 20 + self.rng.below(40);
            let out = format!(
                "\x1b[1;32m    Finished\x1b[0m `release` profile [optimized] target(s) in {t}.{}s\r\n\r\n\
                 \x1b[1;32m$\x1b[0m cargo build --release\r\n",
                self.rng.below(10)
            );
            Some((out.into_bytes(), Duration::from_millis(2500)))
        }
    }
}

const AGENT_TEXT: &[&str] = &[
    "I'll split the GUI into a platform-neutral library and thin shells. The app state is a pure \
     `update(event) -> effects` function, so layout, hit-testing and the tab/pane lifecycle are unit \
     tests instead of screenshots.",
    "Pane output never touches chrome: the render plan stays `Panes`, only the dirty rows of that pane's \
     instance buffer are rewritten, and an unchanged display list uploads zero bytes.",
    "Next: the browser transport. Until then the web build runs this very demo, with WebGPU where the \
     browser has it and WebGL2 otherwise.",
];

/// An agent "typing" a reply character by character.
struct Agent {
    para: usize,
    pos: usize,
    /// Column of the cursor, for word wrapping like a real agent UI.
    col: usize,
    rng: Rng,
}

/// The agent wraps its prose at word boundaries at this width.
const AGENT_WRAP: usize = 64;
impl Script for Agent {
    fn start(&mut self) -> Vec<u8> {
        b"\x1b[38;5;209m\xe2\x97\x8f claude\x1b[0m  \x1b[2mworking in tg/merry-stream\x1b[0m\r\n\r\n".to_vec()
    }
    fn step(&mut self) -> Option<(Vec<u8>, Duration)> {
        let text = AGENT_TEXT[self.para % AGENT_TEXT.len()];
        if self.pos == 0 {
            self.pos = 1;
            self.col = 2;
            return Some((b"\x1b[1;36m> \x1b[0m".to_vec(), Duration::from_millis(300)));
        }
        let rest = &text[self.pos - 1..];
        match rest.chars().next() {
            Some(c) => {
                self.pos += c.len_utf8();
                let mut out = Vec::new();
                if c == ' ' {
                    let word = rest[1..].split(' ').next().map_or(0, |w| w.chars().count());
                    if self.col + 1 + word > AGENT_WRAP {
                        self.col = 2;
                        return Some((b"\r\n  ".to_vec(), Duration::from_millis(25)));
                    }
                }
                self.col += 1;
                if c == '`' {
                    out.extend_from_slice(b"\x1b[33m`\x1b[0m");
                } else {
                    let mut b = [0u8; 4];
                    out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
                }
                let d = if c == ' ' {
                    25
                } else {
                    12 + self.rng.below(30)
                };
                Some((out, Duration::from_millis(d)))
            }
            None => {
                self.pos = 0;
                self.col = 0;
                self.para += 1;
                Some((b"\r\n\r\n".to_vec(), Duration::from_millis(1800)))
            }
        }
    }
}

/// A `top`-style dashboard redrawn in place once a second (row damage: only
/// the rows whose numbers changed are rebuilt).
struct Top {
    tick: u64,
    rng: Rng,
}
impl Top {
    fn frame(&mut self) -> Vec<u8> {
        let mut s = String::from("\x1b[H");
        s.push_str(&format!(
            "\x1b[1mthegn demo\x1b[0m  up {}s  load {:.2} {:.2} {:.2}\x1b[K\r\n\x1b[K\r\n",
            self.tick,
            self.rng.below(300) as f64 / 100.0,
            self.rng.below(200) as f64 / 100.0,
            self.rng.below(150) as f64 / 100.0
        ));
        s.push_str(
            "\x1b[7m  PID USER      CPU%  MEM%  COMMAND                          \x1b[0m\x1b[K\r\n",
        );
        let procs = [
            "thegn daemon",
            "cargo build",
            "rust-analyzer",
            "claude",
            "thegn-gui",
            "zsh",
            "tail -f",
        ];
        for (i, p) in procs.iter().enumerate() {
            let cpu = self.rng.below(900) as f64 / 10.0;
            let color = if cpu > 60.0 {
                31
            } else if cpu > 25.0 {
                33
            } else {
                32
            };
            s.push_str(&format!(
                "{:>5} demo   \x1b[{color}m{:>6.1}\x1b[0m {:>5.1}  {p}\x1b[K\r\n",
                4100 + i * 17,
                cpu,
                self.rng.below(200) as f64 / 10.0
            ));
        }
        let bar = (self.tick % 30) as usize;
        s.push_str(&format!(
            "\r\n cpu [\x1b[32m{}\x1b[0m{}]\x1b[K",
            "|".repeat(bar),
            " ".repeat(30 - bar)
        ));
        s.into_bytes()
    }
}
impl Script for Top {
    fn start(&mut self) -> Vec<u8> {
        let mut v = b"\x1b[2J\x1b[?25l".to_vec();
        v.extend(self.frame());
        v
    }
    fn step(&mut self) -> Option<(Vec<u8>, Duration)> {
        self.tick += 1;
        Some((self.frame(), Duration::from_millis(1000)))
    }
}

/// A log tail.
struct Logs {
    n: u64,
    rng: Rng,
}
impl Script for Logs {
    fn start(&mut self) -> Vec<u8> {
        b"\x1b[2m$ tail -f ~/.local/state/thegn/logs/thegn.log\x1b[0m\r\n".to_vec()
    }
    fn step(&mut self) -> Option<(Vec<u8>, Duration)> {
        self.n += 1;
        let (lvl, color) = match self.rng.below(10) {
            0 => ("WARN", 33),
            1 => ("DEBUG", 2),
            _ => ("INFO", 32),
        };
        let what = [
            "thegn::frame: render_p50_us=412 render_busy_ratio=0.002",
            "thegn::hydrate: worktrees=5 sessions=6 elapsed_ms=3",
            "thegn::daemon: session attached client=thegn-gui-1",
            "thegn::git_watch: ref moved refs/heads/main",
            "thegn::perf: idle wakes=0 cpu=0.0%",
        ];
        let line = format!(
            "\x1b[2m12:{:02}:{:02}.{:03}\x1b[0m \x1b[{color}m{lvl:>5}\x1b[0m {}\r\n",
            (self.n / 60) % 60,
            self.n % 60,
            self.rng.below(1000),
            what[self.rng.below(what.len() as u64) as usize]
        );
        Some((
            line.into_bytes(),
            Duration::from_millis(250 + self.rng.below(900)),
        ))
    }
}

/// A finished `cargo test` (the exited session): output, no stream.
struct Finished;
impl Script for Finished {
    fn start(&mut self) -> Vec<u8> {
        let mut s = String::from("\x1b[1;32m$\x1b[0m cargo test\r\n");
        for t in [
            "layout::splits",
            "hit::tabs",
            "app::observer_never_types",
            "view::pane_output_is_panes_only",
        ] {
            s.push_str(&format!("test {t} ... \x1b[32mok\x1b[0m\r\n"));
        }
        s.push_str("\r\ntest result: \x1b[32mok\x1b[0m. 4 passed; 0 failed\r\n");
        s.into_bytes()
    }
    fn step(&mut self) -> Option<(Vec<u8>, Duration)> {
        None
    }
}

/// A tiny text-only screen for a launched catalog program.
struct LaunchDemo(&'static str);
impl Script for LaunchDemo {
    fn start(&mut self) -> Vec<u8> {
        let screen = match self.0 {
            "lazygit" => {
                "\x1b[1mlazygit\x1b[0m · demo\r\nFiles  Status  Branches\r\nM gui/thegn-gui/src/app.rs\r\n"
            }
            "claude" => "\x1b[1mClaude\x1b[0m · demo\r\nReady to work in this worktree.\r\n",
            "cargo" => "$ cargo test\r\n   Compiling thegn-gui …\r\n",
            _ => "$ ",
        };
        screen.as_bytes().to_vec()
    }
    fn step(&mut self) -> Option<(Vec<u8>, Duration)> {
        None
    }
}

/// A stand-in for thegn's TUI in TUI mode: it switches on what the real one
/// does (alternate screen, mouse reporting with SGR, bracketed paste, focus
/// reports, `modifyOtherKeys`) and shows the bytes it is sent, so keys, mouse,
/// paste and focus can be checked in a browser without a daemon.
#[derive(Default)]
pub struct DemoTui {
    seen: Vec<String>,
    rows: u16,
    cols: u16,
    exited: bool,
}
impl DemoTui {
    const KEEP: usize = 14;

    /// One input chunk as text: ESC and control bytes spelled out.
    fn spell(bytes: &[u8]) -> String {
        bytes
            .iter()
            .map(|b| match b {
                0x1b => "ESC".to_string(),
                0x00..=0x1f => format!("^{}", char::from(b + 0x40)),
                0x7f => "DEL".to_string(),
                _ => char::from(*b).to_string(),
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn screen(&self) -> String {
        let mut s = String::from(
            "\x1b[2J\x1b[H\x1b[1;38;2;120;200;180m thegn \x1b[0m browser TUI fixture\r\n",
        );
        s.push_str(&format!("\x1b[38;2;240;180;80mgeometry\x1b[0m {} rows x {} cols  ·  COLORTERM=truecolor  ·  Unicode=basic\r\n", self.rows, self.cols));
        s.push_str("\x1b[38;2;120;200;180mTruecolor sample\x1b[0m  ─┬─  █▓▒░  ●  mouse SGR, paste, focus and key reporting\r\n");
        s.push_str("\x1b[2mInput receipts follow. Press q to exit the fixture, or Ctrl+Shift+Space to return to native UI.\x1b[0m\r\n\r\n");
        for line in &self.seen {
            s.push_str(&format!(" \x1b[36m>\x1b[0m {line}\x1b[K\r\n"));
        }
        s
    }
}
impl Script for DemoTui {
    fn start(&mut self) -> Vec<u8> {
        let modes = "\x1b[?1000h\x1b[?1002h\x1b[?1006h\x1b[?2004h\x1b[?1004h\x1b[>4;2m";
        format!("\x1b[?1049h{modes}{}", self.screen()).into_bytes()
    }
    fn step(&mut self) -> Option<(Vec<u8>, Duration)> {
        None
    }
    fn input(&mut self, bytes: &[u8]) -> Vec<u8> {
        if bytes == b"q" {
            self.exited = true;
            return Vec::new();
        }
        self.seen.push(Self::spell(bytes));
        let over = self.seen.len().saturating_sub(Self::KEEP);
        self.seen.drain(..over);
        self.screen().into_bytes()
    }

    fn resize(&mut self, rows: u16, cols: u16) -> Vec<u8> {
        self.rows = rows;
        self.cols = cols;
        self.screen().into_bytes()
    }

    fn exited(&self) -> bool {
        self.exited
    }
}

/// An interactive shell that echoes and answers a few commands.
pub struct Shell {
    line: String,
    cwd: String,
}
impl Shell {
    fn prompt(&self) -> String {
        let dir = self.cwd.rsplit('/').next().unwrap_or("~");
        format!("\x1b[1;36m{dir}\x1b[0m \x1b[1;35m❯\x1b[0m ")
    }
    fn run(&self, cmd: &str) -> String {
        match cmd.trim() {
            "" => String::new(),
            "ls" => "\x1b[1;34mcrates\x1b[0m  \x1b[1;34mdocs\x1b[0m  \x1b[1;34mgui\x1b[0m  Cargo.toml  justfile  README.md\r\n".into(),
            "pwd" => format!("{}\r\n", self.cwd),
            "help" => "demo shell: try ls, pwd, date, colors, clear\r\n".into(),
            "date" => "Wed Nov 18 12:00:00 UTC 2026\r\n".into(),
            "clear" => "\x1b[2J\x1b[H".into(),
            "colors" => {
                let mut s = String::new();
                for i in 0..16 {
                    s.push_str(&format!("\x1b[48;5;{i}m  \x1b[0m"));
                }
                s.push_str("\r\n");
                s
            }
            other => format!("demo: command not found: {}\r\n", other.split_whitespace().next().unwrap_or("")),
        }
    }
}
impl Script for Shell {
    fn start(&mut self) -> Vec<u8> {
        format!(
            "\x1b[2mthegn demo shell — type `help`\x1b[0m\r\n{}",
            self.prompt()
        )
        .into_bytes()
    }
    fn step(&mut self) -> Option<(Vec<u8>, Duration)> {
        None
    }
    fn input(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = String::new();
        for ch in String::from_utf8_lossy(bytes).chars() {
            match ch {
                '\r' | '\n' => {
                    out.push_str("\r\n");
                    out.push_str(&self.run(&self.line));
                    self.line.clear();
                    out.push_str(&self.prompt());
                }
                '\u{7f}' | '\u{8}' => {
                    if self.line.pop().is_some() {
                        out.push_str("\u{8} \u{8}");
                    }
                }
                '\u{3}' => {
                    self.line.clear();
                    out.push_str("^C\r\n");
                    out.push_str(&self.prompt());
                }
                c if !c.is_control() => {
                    self.line.push(c);
                    out.push(c);
                }
                _ => {}
            }
        }
        out.into_bytes()
    }
}

/// The script for a session id.
pub fn script_for(session: &str, cwd: &str) -> Box<dyn Script> {
    let seed = session.bytes().fold(0x9e37_79b9_7f4a_7c15u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    }) | 1;
    let rng = Rng(seed);
    match session.split('-').next().unwrap_or("") {
        "launch" => Box::new(LaunchDemo(match session.split('-').nth(1).unwrap_or("") {
            "lazygit" => "lazygit",
            "claude" => "claude",
            "cargo" => "cargo",
            _ => "shell",
        })),
        "build" => Box::new(Build { i: 0, rng }),
        "agent" => Box::new(Agent {
            para: 0,
            pos: 0,
            col: 0,
            rng,
        }),
        "top" => Box::new(Top { tick: 0, rng }),
        "logs" => Box::new(Logs { n: 0, rng }),
        "test" => Box::new(Finished),
        "tui" => Box::new(DemoTui::default()),
        _ => Box::new(Shell {
            line: String::new(),
            cwd: cwd.to_string(),
        }),
    }
}

pub(crate) fn panel_for(worktree: &str) -> PanelData {
    let dir = worktree.rsplit('/').next().unwrap_or("");
    let files = |v: &[(&str, &str)]| {
        v.iter()
            .map(|(c, p)| GitFile {
                code: (*c).to_string(),
                path: (*p).to_string(),
                // The demo daemon hashes nothing: any non-empty id is accepted.
                blob: if c.starts_with('D') || c.ends_with('D') {
                    String::new()
                } else {
                    format!("demo-blob-{p}")
                },
            })
            .collect::<Vec<_>>()
    };
    match dir {
        "merry-stream" => PanelData {
            git: Ok(files(&[
                ("M ", "gui/thegn-gui/src/app.rs"),
                (" M", "gui/thegn-gui/src/view.rs"),
                ("A ", "gui/thegn-gui/src/layout.rs"),
                ("??", "gui/web/index.html"),
            ])),
            index_tree: Some("demo-index-tree-merry-stream".into()),
            pr: Ok(Some(PrInfo {
                number: 2171,
                title: "feat(gui): native client shell".into(),
                state: "OPEN".into(),
                draft: true,
            })),
            ci: Ok(vec![
                CiRun {
                    name: "ci / lint".into(),
                    state: "success".into(),
                },
                CiRun {
                    name: "ci / test".into(),
                    state: "in_progress".into(),
                },
                CiRun {
                    name: "ci / smoke".into(),
                    state: "queued".into(),
                },
            ]),
        },
        "main" => PanelData {
            git: Ok(Vec::new()),
            index_tree: Some("demo-index-tree-main".into()),
            pr: Ok(None),
            ci: Ok(vec![CiRun {
                name: "nightly".into(),
                state: "success".into(),
            }]),
        },
        _ => PanelData {
            git: Ok(files(&[(" M", "src/lib.rs")])),
            index_tree: Some("demo-index-tree-other".into()),
            pr: Ok(Some(PrInfo {
                number: 88,
                title: "Agent session driver".into(),
                state: "OPEN".into(),
                draft: false,
            })),
            ci: Err(PanelErr::classify(
                Some(412),
                Some("failed_precondition"),
                "ci.runs: no forge configured (demo)",
            )),
        },
    }
}

struct Slot {
    generation: u64,
    input: mpsc::UnboundedSender<ScriptEvent>,
    session: String,
    /// Observers are read-only, as on a real daemon.
    interactive: bool,
    term: Arc<PaneTerm>,
    _cancel: oneshot::Sender<()>,
}

enum ScriptEvent {
    Input(Vec<u8>),
    Resize(u16, u16),
}

struct Demo {
    sink: NetSink,
    /// Numbers every topic the demo publishes, as a daemon would.
    publisher: RefCell<Publisher>,
    /// The topics the app follows (the panels it asked for).
    followed: RefCell<BTreeSet<Topic>>,
    sessions: RefCell<Vec<SessionInfo>>,
    slots: RefCell<HashMap<PaneId, Slot>>,
    next_gen: Cell<u64>,
    next_session: Cell<u32>,
    /// The demo's index: what staging, unstaging, discarding and committing change.
    git: RefCell<git::GitModel>,
    /// The worktrees and sidebar detail the sidebar verbs change.
    side: RefCell<sidebar::State>,
    /// Demo notification view.
    notifications: RefCell<crate::net::views::NotificationsData>,
    /// Account bindings and access controls persist across demo requests.
    bindings: RefCell<HashMap<String, thegn_proto::control_dto::BindingsReply>>,
}

impl Demo {
    fn bindings_snapshot(&self, worktree: String) -> thegn_proto::control_dto::BindingsReply {
        self.bindings
            .borrow_mut()
            .entry(worktree.clone())
            .or_insert_with(|| bindings::snapshot(worktree))
            .clone()
    }

    /// Publish the worktree list and the sidebar detail, as the daemon's
    /// `worktrees` and `sidebar` topics.
    fn publish_sidebar(&self) {
        let side = self.side.borrow();
        let mut p = self.publisher.borrow_mut();
        self.sink.send(p.worktrees(side.worktrees.clone()));
        self.sink.send(p.sidebar(side.detail.clone()));
    }

    /// Apply a sidebar verb and answer it.
    fn sidebar_op(&self, op: crate::net::SidebarOp) {
        let what = op.cmd.done_label();
        let result = self.side.borrow_mut().apply(&op.cmd);
        if result.is_ok() {
            self.publish_sidebar();
        }
        self.sink.send(NetEvent::SidebarResult {
            id: op.id,
            what,
            result,
        });
    }

    /// Publish the roster and the status that counts it, as the daemon's
    /// `sessions` and `status` topics.
    fn publish_roster(&self) {
        let roster = self.sessions.borrow().clone();
        let count = u32::try_from(roster.len()).unwrap_or(u32::MAX);
        let mut p = self.publisher.borrow_mut();
        self.sink.send(p.sessions(roster));
        self.sink.send(p.publish(
            Topic::Status,
            ViewBody::Status(StatusSummary {
                daemon_version: "demo".into(),
                daemon_id: "demo".into(),
                session_count: count,
                accepting: true,
            }),
        ));
    }

    /// Persist a scripted exit only while the exiting pump still owns its pane.
    fn exit_session(&self, pane: PaneId, generation: u64, code: i32) {
        let Some(session) = self
            .slots
            .borrow()
            .get(&pane)
            .filter(|slot| slot.generation == generation)
            .map(|slot| slot.session.clone())
        else {
            return;
        };
        let now = web_time::SystemTime::now()
            .duration_since(web_time::UNIX_EPOCH)
            .map_or(0, |duration| {
                duration.as_millis().min(i64::MAX as u128) as i64
            });
        if let Some(info) = self
            .sessions
            .borrow_mut()
            .iter_mut()
            .find(|info| info.id == session)
        {
            info.exited_at_ms = Some(now);
            info.exit_code = Some(code);
            info.attached_clients = 0;
        }
        let panes: Vec<PaneId> = self
            .slots
            .borrow()
            .iter()
            .filter(|(_, slot)| slot.session == session)
            .map(|(pane, _)| *pane)
            .collect();
        for pane in panes {
            self.slots.borrow_mut().remove(&pane);
            self.sink.send(NetEvent::PaneStatus {
                pane,
                status: PaneStatus::Exited(Some(code)),
            });
        }
        self.publish_roster();
    }

    /// Publish `worktree`'s panel (the demo has no git: it is scripted).
    fn publish_panel(&self, worktree: &str) {
        let mut panel = panel_for(worktree);
        let mut model = self.git.borrow_mut();
        if model.serves(worktree) {
            panel.git = Ok(model.panel_files(worktree));
            panel.index_tree = Some(model.index_tree(worktree));
        }
        drop(model);
        let ev = self.publisher.borrow_mut().panel(worktree, panel);
        self.sink.send(ev);
    }

    fn publish_review(&self, worktree: &str) {
        let mut snapshot = review::snapshot();
        if let Some(pr) = &snapshot.pull_request {
            snapshot.base = pr.base.clone();
            snapshot.mergeability = pr.mergeability.clone();
            snapshot.labels = pr.labels.clone();
            snapshot.body = Some(pr.description.clone());
            snapshot.reviews = pr
                .reviewers
                .iter()
                .map(|r| crate::net::review::ReviewSubmission {
                    author: r.name.clone(),
                    state: r.state.clone(),
                    ..Default::default()
                })
                .collect();
            snapshot.comments = pr
                .comments
                .iter()
                .map(|c| crate::net::review::ReviewComment {
                    author: c.author.clone(),
                    body: c.body.clone(),
                    created_at: c.created_at.clone(),
                    ..Default::default()
                })
                .collect();
            snapshot.threads = pr.threads.clone();
        }
        let topic = Topic::Panel {
            worktree: worktree.to_owned(),
            section: crate::net::PanelSection::Review,
        };
        let ev = self
            .publisher
            .borrow_mut()
            .publish(topic, ViewBody::PanelReview(Box::new(snapshot)));
        self.sink.send(ev);
    }

    /// Publish a status-bar topic's body (weather, metrics, usage).
    fn publish_widget(&self, topic: &Topic) {
        let body = match topic {
            Topic::Weather => ViewBody::Weather(Some(widgets::weather())),
            Topic::Plugins => ViewBody::Plugins(widgets::plugins()),
            Topic::Metrics => ViewBody::Metrics(widgets::metrics()),
            Topic::Usage => ViewBody::Usage(widgets::usage()),
            Topic::Pipeline => {
                let now = web_time::SystemTime::now()
                    .duration_since(web_time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as i64);
                ViewBody::Pipeline(thegn_proto::view::PipelineView {
                    rows: vec![
                        thegn_proto::view::PipelineRowView {
                            id: 41,
                            stage: "implement".into(),
                            status: "running".into(),
                            issue: "GUI-42".into(),
                            worktree: "merry-stream".into(),
                            worktree_path: format!("{HOME}/thegn/merry-stream"),
                            agent: "codex".into(),
                            dispatched_at_ms: now.saturating_sub(4 * 60_000),
                            age: String::new(),
                            session_id: Some("agent-2c91".into()),
                        },
                        thegn_proto::view::PipelineRowView {
                            id: 42,
                            stage: "review".into(),
                            status: "queued".into(),
                            issue: "GUI-39".into(),
                            worktree: "quiet-river".into(),
                            worktree_path: format!("{HOME}/thegn/quiet-river"),
                            agent: "reviewer".into(),
                            dispatched_at_ms: now.saturating_sub(90_000),
                            age: String::new(),
                            session_id: None,
                        },
                    ],
                    truncated: false,
                })
            }
            Topic::Shares => ViewBody::Shares(thegn_proto::view::SharesView {
                items: vec![
                    thegn_proto::view::ShareViewItem {
                        kind: "share".into(),
                        target: "port 3000".into(),
                        url: Some("https://demo.example.test/preview".into()),
                        expires_at_ms: None,
                        worktree: format!("{HOME}/thegn/merry-stream"),
                        ..Default::default()
                    },
                    thegn_proto::view::ShareViewItem {
                        kind: "forward".into(),
                        target: "8080 → 18080".into(),
                        url: None,
                        expires_at_ms: None,
                        worktree: format!("{HOME}/thegn/quiet-river"),
                        ..Default::default()
                    },
                ],
                truncated: false,
            }),
            Topic::Calendar { year, month } => {
                ViewBody::Calendar(Box::new(demo_calendar(*year, *month)))
            }
            Topic::Notifications => ViewBody::Notifications(self.notifications.borrow().clone()),
            Topic::Config => ViewBody::Config(crate::net::ConfigData::default()),
            _ => return,
        };
        let ev = self.publisher.borrow_mut().publish(topic.clone(), body);
        self.sink.send(ev);
    }
}

/// A month of demo events for a user in Los Angeles, with the zone math the
/// daemon would send (the demo has no zone database either: offsets are fixed).
fn demo_calendar(year: i32, month: u32) -> thegn_proto::view::CalendarView {
    use crate::surfaces::calendar::{
        civil_from_days, date_from_unix_ms, date_key, days_from_civil, days_in_month,
    };
    use thegn_proto::view::{CalendarClockZone, CalendarDayView, CalendarView};
    const HOME: i32 = -480;
    let now = web_time::SystemTime::now()
        .duration_since(web_time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let (ty, tm, td) = date_from_unix_ms(now.saturating_add_signed(i64::from(HOME) * 60_000));
    let timed = |title: &str, date: &str, start: u32, end: u32| {
        serde_json::json!({"title": title, "calendar": "work",
            "when": {"all_day": false, "start_date": date, "start_minute": start, "end_date": date, "end_minute": end}})
    };
    let all_day = |title: &str, date: &str, end_date: &str| {
        serde_json::json!({"title": title, "calendar": "work",
            "when": {"all_day": true, "start_date": date, "end_date": end_date}})
    };
    let mut days = Vec::new();
    let last = days_in_month(year, month);
    if (ty, tm) == (year, month) {
        let date = date_key((year, month, td));
        days.push(CalendarDayView {
            date: date.clone(),
            events: vec![
                all_day(
                    "Release freeze",
                    &date,
                    &date_key(civil_from_days(days_from_civil(year, month, td) + 1)),
                ),
                timed("Planning check-in", &date, 9 * 60 + 30, 10 * 60),
                timed("Design review", &date, 14 * 60, 15 * 60 + 30),
            ],
        });
    }
    let mid = 15.min(last);
    let date = date_key((year, month, mid));
    days.push(CalendarDayView {
        date: date.clone(),
        events: vec![timed("Team lunch", &date, 12 * 60, 13 * 60)],
    });
    let clock =
        |label: &str, zone: &str, format: &str, offset: i32, home: bool| CalendarClockZone {
            label: label.into(),
            zone: zone.into(),
            format: format.into(),
            show_date: false,
            is_home: home,
            utc_offset_minutes: offset,
            next_transition_at_ms: None,
            offset_after_minutes: None,
        };
    CalendarView {
        year,
        month,
        week_start: "monday".into(),
        show_agenda: true,
        agenda_rows: 5,
        show_markers: true,
        has_sources: true,
        home_zone: "America/Los_Angeles".into(),
        home_utc_offset_minutes: HOME,
        clocks: vec![
            clock("home", "America/Los_Angeles", "h24", HOME, true),
            clock("berlin", "Europe/Berlin", "h24", 60, false),
            clock("tokyo", "Asia/Tokyo", "h24", 540, false),
        ],
        days,
        ..Default::default()
    }
}

/// Run the demo driver until [`NetCmd::Shutdown`].
pub async fn run(mut cmds: mpsc::UnboundedReceiver<NetCmd>, sink: NetSink) {
    let demo = Rc::new(Demo {
        sink: sink.clone(),
        publisher: RefCell::new(Publisher::new(1).reporting_freshness()),
        followed: RefCell::new(BTreeSet::new()),
        sessions: RefCell::new(sessions()),
        slots: RefCell::new(HashMap::new()),
        next_gen: Cell::new(0),
        next_session: Cell::new(2),
        git: RefCell::new(git::GitModel::default()),
        side: RefCell::new(sidebar::State::new()),
        notifications: RefCell::new(notifications::initial()),
        bindings: RefCell::new(HashMap::new()),
    });
    sink.send(NetEvent::Conn(ConnState::Demo));
    // The demo behaves like a daemon that serves the view stream and enforces
    // read-only observers: it publishes the very topics a daemon does.
    sink.send(NetEvent::Features(DaemonFeatures {
        views_v1: true,
        observer_readonly: true,
        sidebar_v1: true,
        git_index_v1: true,
        git_discard_v1: true,
        ci_control_v1: true,
        review_v1: true,
        notifications_v1: true,
        search_v1: true,
        calendar_v1: true,
        pipeline_v1: true,
        shares_v1: true,
        plugins_v1: true,
    }));
    sink.send(NetEvent::LaunchFeature(true));
    sink.send(NetEvent::Hello {
        server: "demo (no daemon)".into(),
    });
    demo.publish_sidebar();
    demo.publish_roster();
    sink.send(NetEvent::Activity {
        session: "agent-2c91".into(),
        state: "working".into(),
    });
    while let Some(cmd) = cmds.next().await {
        match cmd {
            NetCmd::Refresh => {
                demo.publish_roster();
                let followed: Vec<Topic> = demo.followed.borrow().iter().cloned().collect();
                for t in followed {
                    if let Some(w) = t.worktree() {
                        demo.publish_panel(w);
                    }
                }
            }
            NetCmd::Subscribe(topic) => {
                demo.followed.borrow_mut().insert(topic.clone());
                match &topic {
                    // Subscribing to a held topic resends it, as on a daemon.
                    Topic::Panel { worktree, section: crate::net::PanelSection::Review } => demo.publish_review(worktree),
                    Topic::Panel { worktree, .. } => demo.publish_panel(worktree),
                    Topic::Sessions | Topic::Status => demo.publish_roster(),
                    Topic::Worktrees | Topic::Sidebar => demo.publish_sidebar(),
                    Topic::Weather | Topic::Metrics | Topic::Usage | Topic::Notifications | Topic::Config | Topic::Calendar { .. } | Topic::Pipeline | Topic::Shares | Topic::Plugins => demo.publish_widget(&topic),
                    Topic::Other(_) => {}
                }
            }
            NetCmd::Unsubscribe(topic) => {
                demo.followed.borrow_mut().remove(&topic);
            }
            NetCmd::Attach { pane, term, session, rows, cols, interactive } => {
                let info = demo.sessions.borrow().iter().find(|s| s.id == session).cloned();
                let (r, c) = match (&info, interactive) {
                    (Some(s), false) => (s.rows, s.cols),
                    _ => (rows, cols),
                };
                let cwd = info.as_ref().and_then(|s| s.cwd.clone()).unwrap_or_default();
                let exited = info.as_ref().and_then(|s| s.exited_at_ms).is_some();
                start(&demo, pane, term, session, cwd, r, c, exited.then(|| info.and_then(|s| s.exit_code)), interactive);
            }
            NetCmd::Open { pane, term, worktree, rows, cols, kind } => {
                let n = demo.next_session.get();
                demo.next_session.set(n + 1);
                let (id, program) = match kind {
                    OpenKind::Shell => (format!("shell-{n:04}"), "zsh"),
                    OpenKind::Tui => (format!("tui-{n:04}"), "thegn"),
                    OpenKind::Tool(tool) => (format!("shell-{n:04}"), tool.name()),
                };
                let cwd = worktree.clone().unwrap_or_else(|| HOME.to_string());
                demo.sessions.borrow_mut().push(SessionInfo {
                    id: id.clone(),
                    worktree: worktree.clone(),
                    program: program.into(),
                    cwd: Some(cwd.clone()),
                    rows,
                    cols,
                    attached_clients: 1,
                    ..Default::default()
                });
                sink.send(NetEvent::PaneSession { pane, session: id.clone() });
                demo.publish_roster();
                start(&demo, pane, term, id, cwd, rows, cols, None, true);
            }
            NetCmd::Detach { pane } => {
                demo.slots.borrow_mut().remove(&pane);
            }
            NetCmd::Input { pane, bytes } => {
                if let Some(s) = demo.slots.borrow().get(&pane).filter(|s| s.interactive) {
                    // best-effort: the script task may have just ended.
                    let _ = s.input.unbounded_send(ScriptEvent::Input(bytes));
                }
            }
            NetCmd::Paste { pane, text } => {
                if let Some(s) = demo.slots.borrow().get(&pane).filter(|s| s.interactive) {
                    let _ = s.input.unbounded_send(ScriptEvent::Input(text.into_bytes()));
                }
            }
            NetCmd::Resize { pane, rows, cols } => {
                if let Some(s) = demo.slots.borrow().get(&pane).filter(|s| s.interactive) {
                    // Like a daemon: the PTY changes size, no new snapshot is announced.
                    s.term.resize(rows, cols);
                    let _ = s.input.unbounded_send(ScriptEvent::Resize(rows, cols));
                }
            }
            NetCmd::Kill { session } => {
                if let Some(s) = demo.sessions.borrow_mut().iter_mut().find(|s| s.id == session) {
                    s.exited_at_ms = Some(1);
                    s.exit_code = Some(143);
                }
                let panes: Vec<PaneId> =
                    demo.slots.borrow().iter().filter(|(_, s)| s.session == session).map(|(p, _)| *p).collect();
                for p in panes {
                    demo.slots.borrow_mut().remove(&p);
                    sink.send(NetEvent::PaneStatus { pane: p, status: PaneStatus::Exited(Some(143)) });
                }
                demo.publish_roster();
            }
            NetCmd::SessionAction(action) => sink.send(session_actions::result(action)),
            NetCmd::NotificationRead { id, req } => demo.mark_notification(Some(id), req, false),
            NetCmd::NotificationReadAll { req } => demo.mark_notification(None, req, true),
            NetCmd::Sidebar(op) => demo.sidebar_op(op),
            NetCmd::GitDiffList { worktree, req, .. } => {
                let files = demo.git.borrow_mut().diff_files(&worktree, thegn_proto::control_dto::GitDiffAgainst::Base);
                sink.send(NetEvent::GitDiffList { req, result: Ok(GitDiffReply { worktree, diff_id: "demo-diff".into(), base: "main".into(), target: "a1b2c3d".into(), total_files: files.len(), files, next_offset: None, file: None }) });
            }
            NetCmd::GitDiffListAgainst { worktree, against, req, .. } => {
                let files = demo.git.borrow_mut().diff_files(&worktree, against);
                sink.send(NetEvent::GitDiffList { req, result: Ok(GitDiffReply { worktree, diff_id: "demo-diff-index".into(), base: "HEAD".into(), target: "INDEX".into(), total_files: files.len(), files, next_offset: None, file: None }) });
            }
            NetCmd::GitDiffFile { path, req, .. } => {
                let file = GitDiffFileBody { path, blob: "demo-blob".into(), total_hunks: 1, next_offset: None, hunks: vec![GitDiffHunk { header: "@@ -1,3 +1,4 @@".into(), truncated: false, lines: vec![
                    GitDiffLine { kind: GitDiffLineKind::Context, text: "fn main() {".into(), old_lineno: Some(1), new_lineno: Some(1) },
                    GitDiffLine { kind: GitDiffLineKind::Del, text: "    println!(\"hello\");".into(), old_lineno: Some(2), new_lineno: None },
                    GitDiffLine { kind: GitDiffLineKind::Add, text: "    println!(\"hello, diff\");".into(), old_lineno: None, new_lineno: Some(2) },
                    GitDiffLine { kind: GitDiffLineKind::Add, text: "    Ok(())".into(), old_lineno: None, new_lineno: Some(3) },
                    GitDiffLine { kind: GitDiffLineKind::Context, text: "}".into(), old_lineno: Some(3), new_lineno: Some(4) },
                ] }] };
                sink.send(NetEvent::GitDiffFile { req, result: Ok(file) });
            }
            NetCmd::GitDiffFileAgainst { worktree, path, against, req, .. } => {
                let n = demo.git.borrow_mut().hunk_count(&worktree, &path, against);
                let file = GitDiffFileBody { path, blob: "demo-blob".into(), total_hunks: n as usize, next_offset: None, hunks: git::hunks(n) };
                // A fingerprint like the daemon's: SHA-256 hex, so a stage built from it is well formed.
                sink.send(NetEvent::GitDiffFileFingerprint { req, result: Ok(("d".repeat(64), file)) });
            }
            NetCmd::GitStageLines { worktree, path, req, hunks, target, .. } => {
                use thegn_proto::control_dto::GitStageTarget as T;
                let whole = hunks.iter().all(|h| h.lines.is_none());
                let op = match (target, whole) {
                    (T::Unstaged, true) => "stage hunk",
                    (T::Unstaged, false) => "stage lines",
                    (T::Staged, true) => "unstage hunk",
                    (T::Staged, false) => "unstage lines",
                };
                // A part of a file: the file keeps its worktree change, so it is
                // in both views afterwards.
                match target {
                    T::Unstaged => demo.git.borrow_mut().stage(&worktree, std::slice::from_ref(&path), false),
                    T::Staged => demo.git.borrow_mut().unstage(&worktree, Some(std::slice::from_ref(&path)), false),
                };
                sink.send(NetEvent::GitResult { req, operation: op.into(), result: Ok(format!("{path}: 2 line changes")) });
                demo.publish_panel(&worktree);
            }
            NetCmd::GitUnstage { worktree, paths, all, req } => {
                let n = demo.git.borrow_mut().unstage(&worktree, (!all).then_some(paths.as_slice()), true);
                sink.send(NetEvent::GitResult { req, operation: if all { "unstage all" } else { "unstage" }.into(), result: Ok(format!("unstaged {n} file(s)")) });
                demo.publish_panel(&worktree);
            }
            NetCmd::GitDiscard { worktree, files, req } => {
                // Like the daemon: a file offered with no content id is left alone.
                let (kept, skipped): (Vec<_>, Vec<_>) = files.into_iter().partition(|f| !f.expected_blob.is_empty());
                let mut skipped: Vec<_> = skipped
                    .into_iter()
                    .map(|f| thegn_proto::control_dto::GitDiscardSkipped { path: f.path, reason: "content changed since review".into() })
                    .collect();
                let mut discarded = 0;
                for f in kept {
                    if demo.git.borrow_mut().discard(&worktree, &f.path) {
                        discarded += 1;
                    } else {
                        skipped.push(thegn_proto::control_dto::GitDiscardSkipped { path: f.path, reason: "no worktree changes".into() });
                    }
                }
                sink.send(NetEvent::GitDiscardResult { req, result: Ok(thegn_proto::control_dto::GitDiscardReply { discarded, skipped }) });
                demo.publish_panel(&worktree);
            }
            NetCmd::CiRerun { req, run_id, scope, .. } => sink.send(NetEvent::CiResult {
                req,
                op: match scope {
                    thegn_proto::control_dto::CiRerunScope::All => crate::net::CiOp::RerunAll,
                    thegn_proto::control_dto::CiRerunScope::Failed => crate::net::CiOp::RerunFailed,
                    thegn_proto::control_dto::CiRerunScope::FailedOrCanceled => crate::net::CiOp::RerunFailedOrCancelled,
                },
                run_id,
                result: Ok("demo".into()),
            }),
            NetCmd::CiCancel { req, run_id, .. } => sink.send(NetEvent::CiResult { req, op: crate::net::CiOp::Cancel, run_id, result: Ok("cancelled".into()) }),
            NetCmd::CiTrigger { req, workflow, .. } => sink.send(NetEvent::CiResult { req, op: crate::net::CiOp::Trigger, run_id: workflow, result: Ok("demo".into()) }),
            NetCmd::GitStage { worktree, paths, staged, req } => {
                let n = if staged {
                    demo.git.borrow_mut().stage(&worktree, &paths, true)
                } else {
                    demo.git.borrow_mut().unstage(&worktree, Some(&paths), true)
                };
                sink.send(NetEvent::GitResult { req, operation: if staged { "stage" } else { "unstage" }.into(), result: Ok(format!("{} {n} file(s)", if staged { "staged" } else { "unstaged" })) });
                demo.publish_panel(&worktree);
            }
            NetCmd::GitCommit { worktree, message, req, .. } => {
                demo.git.borrow_mut().commit(&worktree);
                sink.send(NetEvent::GitResult { req, operation: "commit".into(), result: Ok(format!("commit created: {}", message.lines().next().unwrap_or(""))) });
                demo.publish_panel(&worktree);
            }
            NetCmd::GitSync { op, req, .. } => sink.send(NetEvent::GitResult { req, operation: format!("{op:?}").to_lowercase(), result: Ok(match op { GitSyncOp::Fetch => "fetched origin".into(), GitSyncOp::Pull => "up to date".into(), GitSyncOp::Push => "pushed to origin".into() }) }),
            NetCmd::ReviewFetch { surface, req, .. } => {
                let demo = review::snapshot();
                let mut value = serde_json::json!({"pr": demo.pull_request, "checks": {"runs": demo.checks}, "merge": {"queue": demo.merge_queue}, "issues": {"issues": demo.issues}});
                if matches!(surface, crate::net::ReviewSurface::Queues) {
                    value["pr_queue_reply"] = serde_json::json!({"configured": true, "rows": [
                        {"key":"prq-2171","title":"PR #2171 · native client shell","state":"review","author":"reviewer-one","waiting_reason":"2 reviewers"},
                        {"key":"prq-2168","title":"PR #2168 · diff improvements","state":"blocked","waiting_reason":"checks failing"}
                    ], "truncated": false});
                }
                sink.send(NetEvent::ReviewData { req, surface, result: Ok(value) });
            }
            NetCmd::BindingsList { worktree, req } => sink.send(NetEvent::BindingsList { req, result: Ok(demo.bindings_snapshot(worktree)) }),
            NetCmd::BindingsSet { body, req } => {
                let mut state = demo.bindings_snapshot(body.worktree.clone());
                match body.kind {
                    thegn_proto::control_dto::BindingKind::Account => {
                        if let (Some(provider), Some(name)) = (body.provider.as_deref(), body.name.as_deref())
                            && let Some(a) = state.accounts.iter_mut().find(|a| a.provider == provider) { a.active = Some(name.to_owned()); }
                    }
                    thegn_proto::control_dto::BindingKind::Bundle => state.bundles.active = body.name.clone(),
                    thegn_proto::control_dto::BindingKind::Identity => state.identities.active = body.name.clone(),
                }
                state.connections = bindings::connections(&state.accounts);
                demo.bindings.borrow_mut().insert(body.worktree.clone(), state.clone());
                sink.send(NetEvent::BindingsSet { req, result: Ok(state) });
            }
            NetCmd::ConnectionAct { body, req } => {
                let state = bindings::apply(demo.bindings_snapshot(body.worktree.clone()), &body);
                demo.bindings.borrow_mut().insert(body.worktree.clone(), state.clone());
                sink.send(NetEvent::ConnectionAct { req, result: Ok(state) });
            }
            NetCmd::ReviewLogs { req, .. } => sink.send(NetEvent::ReviewData { req, surface: crate::net::ReviewSurface::CheckLogs, result: Ok(serde_json::json!({"logs":[{"text":"running demo check\nstep 1: ok\nstep 2: passed"}]})) }),
            NetCmd::SearchQuery { body, generation } => {
                let rows = if body.query.is_empty() { Vec::new() } else { vec![
                    serde_json::json!({"path":"src/main.rs","line":18,"column":9,"preview":format!("let value = {:?};", body.query),"replacement":null,"worktree":"/demo/alpha"}),
                    serde_json::json!({"path":"src/search.rs","line":42,"column":5,"preview":format!("if text.contains({:?}) {{", body.query),"replacement":null,"worktree":"/demo/alpha"}),
                ]};
                let result = serde_json::from_value(serde_json::json!({"results":rows,"offset":body.offset,"truncated":false})).map_err(|error| error.to_string());
                sink.send(NetEvent::SearchQueryResult { generation, result: result.map_err(crate::net::MutationError::from) });
            }
            NetCmd::SearchReplace { body, generation } => {
                let preview = body.plan_id.is_none();
                let applied = if preview { 0 } else { 2 };
                let rows = if body.query.is_empty() { Vec::new() } else { vec![
                    serde_json::json!({"path":"src/main.rs","line":18,"column":9,"preview":format!("let value = {:?};", body.query),"replacement":body.replacement.clone(),"worktree":body.worktree.clone()}),
                    serde_json::json!({"path":"src/search.rs","line":42,"column":5,"preview":format!("if text.contains({:?}) {{", body.query),"replacement":body.replacement.clone(),"worktree":body.worktree.clone()}),
                ]};
                let files = if preview { Vec::new() } else { vec![
                    serde_json::json!({"path":"src/main.rs","applied":1,"error":null}),
                    serde_json::json!({"path":"src/search.rs","applied":1,"error":null}),
                ]};
                let value = serde_json::json!({"plan_id":body.plan_id.unwrap_or_else(|| "demo-plan-01".into()),"replacements":if preview { rows } else { Vec::new() },"applied":applied,"files":files});
                let result = serde_json::from_value(value).map_err(|error| crate::net::MutationError::from(error.to_string()));
                sink.send(NetEvent::SearchReplaceResult { generation, result });
            }
            NetCmd::LaunchCatalog { generation } => sink.send(NetEvent::LaunchCatalogResult { generation, result: Ok(launch::catalog()) }),
            NetCmd::LaunchOpen { body, generation } => {
                let serial = demo.next_session.get();
                let reply = launch::open(&body.id, serial, &body.worktree, body.rows, body.cols);
                demo.next_session.set(serial.saturating_add(reply.sessions.len() as u32));
                demo.sessions.borrow_mut().extend(reply.sessions.iter().map(crate::live::session_from_wire));
                demo.publish_roster();
                sink.send(NetEvent::LaunchOpenResult { generation, result: Ok(reply) });
            }
            NetCmd::OpenDrawer { token, worktree, rows, cols, tool } => {
                // A fresh demo session, which the app then attaches.
                let n = demo.next_session.get();
                demo.next_session.set(n + 1);
                let id = format!("shell-{n:04}");
                demo.sessions.borrow_mut().push(SessionInfo {
                    id: id.clone(),
                    worktree: Some(worktree.clone()),
                    program: tool.name().into(),
                    cwd: Some(worktree),
                    rows,
                    cols,
                    attached_clients: 0,
                    ..Default::default()
                });
                demo.publish_roster();
                sink.send(NetEvent::DrawerOpened { token, result: Ok(id) });
            }
            NetCmd::ReadSandboxProfile { req, worktree } => {
                sink.send(NetEvent::SandboxProfileRead {
                    req,
                    worktree,
                    result: Ok(None),
                });
            }
            NetCmd::ReadInfo { req, worktree } => {
                sink.send(NetEvent::InfoRead {
                    req,
                    worktree,
                    result: Ok(serde_json::json!({
                        "schema": 1,
                        "report": {
                            "schema": 1,
                            "workspace": [{"key": "workspace.name", "label": "Name",
                                "shown": {"state": "value", "value": "demo"}, "warn": false}],
                            "worktree": [], "workspace_stats": [], "settings": [],
                            "backends": [], "overrides": [], "notes": []
                        },
                        "redacted": ["settings"]
                    })),
                });
            }
            NetCmd::ReadPlacementInspect { req, worktree } => {
                sink.send(NetEvent::PlacementInspectRead {
                    req,
                    worktree: worktree.clone(),
                    result: Ok(thegn_proto::control_dto::PlacementInspectReply {
                        worktree,
                        plan: Some(thegn_proto::control_dto::PlacementPlan {
                            decision: "dedicated".into(),
                            chosen: "demo-host".into(),
                            candidates: vec![thegn_proto::control_dto::PlacementCandidate {
                                host: "demo-host".into(),
                                outcome: "eligible".into(),
                            }],
                        }),
                        last_decision: None,
                    }),
                });
            }
            NetCmd::Shutdown => break,
        }
    }
    demo.slots.borrow_mut().clear();
}

#[allow(clippy::too_many_arguments)]
fn start(
    demo: &Rc<Demo>,
    pane: PaneId,
    term: Arc<PaneTerm>,
    session: String,
    cwd: String,
    rows: u16,
    cols: u16,
    exited: Option<Option<i32>>,
    interactive: bool,
) {
    // Replacing a pane also retires its old input sender and cancellation
    // channel, including when the replacement session has already exited.
    demo.slots.borrow_mut().remove(&pane);
    let generation = demo.next_gen.get() + 1;
    demo.next_gen.set(generation);
    let (cancel_tx, cancel) = oneshot::channel();
    let (input_tx, input) = mpsc::unbounded();
    if exited.is_none() {
        demo.slots.borrow_mut().insert(
            pane,
            Slot {
                generation,
                input: input_tx,
                session: session.clone(),
                interactive,
                term: term.clone(),
                _cancel: cancel_tx,
            },
        );
    }
    let mut script = script_for(&session, &cwd);
    term.reset(rows, cols, &script.start());
    let resized = script.resize(rows, cols);
    if !resized.is_empty() {
        term.feed(&resized);
    }
    demo.sink.pane_output(pane, &term);
    demo.sink.send(NetEvent::PaneStatus {
        pane,
        status: match exited {
            Some(code) => PaneStatus::Exited(code),
            None => PaneStatus::Attached { cols, rows },
        },
    });
    if exited.is_some() {
        return;
    }
    spawn(Box::pin(pump(
        demo.clone(),
        pane,
        generation,
        term,
        script,
        input,
        cancel,
    )));
}

async fn pump(
    demo: Rc<Demo>,
    pane: PaneId,
    generation: u64,
    term: Arc<PaneTerm>,
    mut script: Box<dyn Script>,
    mut input: mpsc::UnboundedReceiver<ScriptEvent>,
    mut cancel: oneshot::Receiver<()>,
) {
    enum Wake {
        Timer,
        Input(Option<ScriptEvent>),
    }
    let mut next = script.step();
    loop {
        // Wait for the script's next chunk, typed input, or cancellation.
        let wake = async {
            match &next {
                Some((_, d)) => match future::select(Box::pin(sleep(*d)), input.next()).await {
                    Either::Left(_) => Wake::Timer,
                    Either::Right((event, _)) => Wake::Input(event),
                },
                None => Wake::Input(input.next().await),
            }
        };
        // Detach drops both senders; prefer cancellation over closed input.
        let wake = match future::select(&mut cancel, Box::pin(wake)).await {
            Either::Left(_) => break,
            Either::Right((wake, _)) => wake,
        };
        match wake {
            // Timer elapsed: emit the chunk, schedule the next.
            Wake::Timer => {
                if let Some((bytes, _)) = next.take() {
                    term.feed(&bytes);
                    demo.sink.pane_output(pane, &term);
                }
                next = script.step();
            }
            Wake::Input(Some(ScriptEvent::Input(bytes))) => {
                let echo = script.input(&bytes);
                if !echo.is_empty() {
                    term.feed(&echo);
                    demo.sink.pane_output(pane, &term);
                }
                if script.exited() {
                    demo.exit_session(pane, generation, 0);
                    break;
                }
            }
            Wake::Input(Some(ScriptEvent::Resize(rows, cols))) => {
                let output = script.resize(rows, cols);
                if !output.is_empty() {
                    term.feed(&output);
                }
                // A geometry-only update still dirties and wakes the UI.
                demo.sink.pane_output(pane, &term);
            }
            Wake::Input(None) => break,
        }
    }
    let mut slots = demo.slots.borrow_mut();
    if slots.get(&pane).is_some_and(|s| s.generation == generation) {
        slots.remove(&pane);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_term::emulator::PaneEmulator;

    fn row(term: &PaneTerm, r: u16) -> String {
        let emu = term.lock();
        let (_, cols) = emu.size();
        let s: String = (0..cols)
            .map(|c| {
                emu.cell(r, c)
                    .map(|g| {
                        if g.text.is_empty() {
                            " ".to_string()
                        } else {
                            g.text
                        }
                    })
                    .unwrap_or_default()
            })
            .collect();
        s.trim_end().to_string()
    }

    #[test]
    fn every_session_maps_into_a_worktree() {
        let paths: Vec<String> = worktrees().into_iter().map(|w| w.path).collect();
        for s in sessions() {
            assert!(paths.contains(s.worktree.as_ref().unwrap()), "{}", s.id);
        }
    }

    #[test]
    fn scripts_produce_terminal_output() {
        for (id, _, _) in SESSIONS {
            let term = PaneTerm::new(30, 100);
            let mut s = script_for(id, "/x/y");
            term.reset(30, 100, &s.start());
            for _ in 0..50 {
                match s.step() {
                    Some((b, d)) => {
                        assert!(d > Duration::ZERO);
                        term.feed(&b);
                    }
                    None => break,
                }
            }
            let text: String = (0..30).map(|r| row(&term, r)).collect();
            assert!(!text.trim().is_empty(), "{id} drew nothing");
        }
    }

    #[test]
    fn the_shell_echoes_and_answers() {
        let mut sh = Shell {
            line: String::new(),
            cwd: "/a/muse".into(),
        };
        let term = PaneTerm::new(10, 60);
        term.reset(10, 60, &sh.start());
        term.feed(&sh.input(b"pwd\r"));
        assert_eq!(row(&term, 1), "muse ❯ pwd");
        assert_eq!(row(&term, 2), "/a/muse");
        term.feed(&sh.input(b"lx\x7fs\r"));
        assert!(row(&term, 4).starts_with("crates"), "{:?}", row(&term, 4));
    }

    #[test]
    fn browser_tui_fixture_reports_capabilities_geometry_and_exit() {
        let mut tui = DemoTui::default();
        let term = PaneTerm::new(24, 80);
        term.reset(24, 80, &tui.start());
        term.feed(&tui.resize(24, 80));
        assert!(row(&term, 1).contains("24 rows x 80 cols"));
        assert!(row(&term, 1).contains("COLORTERM=truecolor"));
        assert!(row(&term, 2).contains("Truecolor sample"));
        assert!(row(&term, 2).contains("█▓▒░"));

        term.feed(&tui.input(b"\x1b[A"));
        assert!((0..24).any(|r| row(&term, r).contains("ESC [ A")));
        term.feed(&tui.resize(30, 100));
        assert!(row(&term, 1).contains("30 rows x 100 cols"));

        assert!(tui.input(b"q").is_empty());
        assert!(tui.exited());
    }
}
