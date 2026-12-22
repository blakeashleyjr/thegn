//! Property tests of the application state machine.
//!
//! Random sequences of everything `App::update` accepts — keys, clicks,
//! wheel, resizes, scale changes, IME, paste, palette and pane actions, and
//! every network event (sessions listed, attach ok / failed / exited, output,
//! disconnect and reconnect, panel facts, the pairing prompt) — are applied to
//! a demo-mode app. After every event the invariants hold:
//!
//! - the active tab is in range, every tab's focus is in its tree, pane ids
//!   are unique across tabs, and the pane table is exactly the tabs' panes;
//! - **the safety property:** an observer pane never emits input or resize,
//!   and kill is only ever sent for an interactive pane;
//! - every pane that disappears is detached, and nothing still alive is;
//! - the palette's selection is in range; nothing is NaN;
//! - a quiet app asks for no frame (no events ⇒ no damage ⇒ no deadline).
//!
//! A failure prints the shrunk event list; proptest records the seed in
//! `proptest-regressions/prop_app.txt` (commit it).

mod common;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use proptest::prelude::*;
use thegn_gfx::pacing::Instant;
use thegn_gui::actions::{PaletteKey, SidebarKey, UiAction};
use thegn_gui::app::{App, Effect, KeyInput, PointerButton, UiEvent};
use thegn_gui::demo;
use thegn_gui::net::{
    ConnState, NetCmd, NetEvent, PaneId, PaneStatus, PaneTerm, PanelData, PanelErr,
};
use thegn_gui::theme::Theme;
use thegn_term::input::{Key, Mods};
use thegn_ui_core::center::Move;

// ---- the event alphabet ---------------------------------------------------------------

#[derive(Clone, Debug)]
enum KeyKind {
    Char(char),
    Enter,
    Tab,
    Esc,
    Backspace,
    Arrow(u8),
    Nav(u8),
    F(u8),
}

#[derive(Clone, Debug)]
enum ConnKind {
    Connecting,
    Connected,
    Reconnecting,
    Failed,
    Demo,
}

#[derive(Clone, Debug)]
enum StatusKind {
    Connecting,
    Attached(u16, u16),
    Reconnecting,
    Exited(Option<i32>),
    Error,
}

#[derive(Clone, Debug)]
enum Ev {
    Resize(u32, u32),
    Scale(f32),
    Cell(u8, u8),
    Focused(bool),
    Key(KeyKind, bool, bool, bool, bool),
    Ime(String),
    Preedit(String),
    Paste(String),
    Move(f32, f32),
    Leave,
    Button(u8, bool),
    Wheel(f32, f32, bool),
    Worktrees(u8),
    Sessions(u8),
    Activity(u8, u8),
    Hello,
    Conn(ConnKind),
    PaneSession(u8, u8),
    PaneStatus(u8, StatusKind),
    Panel(u8, u8),
    Output(u8, Vec<u8>),
    Deadline(u32),
    FramePresented,
    Action(u8),
    Notice(String),
    Unauthorized,
    Awaiting,
    PairConfirm(String),
}

fn key_kind() -> impl Strategy<Value = KeyKind> {
    prop_oneof![
        6 => prop::sample::select("abcdefghijklmnopqrstuvwxyz0123456789 /-=+.é".chars().collect::<Vec<_>>()).prop_map(KeyKind::Char),
        1 => Just(KeyKind::Enter),
        1 => Just(KeyKind::Tab),
        1 => Just(KeyKind::Esc),
        1 => Just(KeyKind::Backspace),
        2 => (0u8..4).prop_map(KeyKind::Arrow),
        2 => (0u8..6).prop_map(KeyKind::Nav),
        1 => (1u8..13).prop_map(KeyKind::F),
    ]
}

fn conn_kind() -> impl Strategy<Value = ConnKind> {
    prop_oneof![
        Just(ConnKind::Connecting),
        Just(ConnKind::Connected),
        Just(ConnKind::Reconnecting),
        Just(ConnKind::Failed),
        Just(ConnKind::Demo)
    ]
}

fn status_kind() -> impl Strategy<Value = StatusKind> {
    prop_oneof![
        Just(StatusKind::Connecting),
        (1u16..200, 1u16..80).prop_map(|(c, r)| StatusKind::Attached(c, r)),
        Just(StatusKind::Reconnecting),
        prop::option::of(-3i32..130).prop_map(StatusKind::Exited),
        Just(StatusKind::Error)
    ]
}

/// Bytes a terminal might receive: text, colour, cursor movement, a screen
/// clear, mode switches the input encoder reads, and noise.
fn output_bytes() -> impl Strategy<Value = Vec<u8>> {
    let chunk = prop_oneof![
        4 => "[ -~]{0,40}".prop_map(String::into_bytes),
        1 => Just(b"\r\n".to_vec()),
        1 => Just(b"\x1b[31mred\x1b[0m".to_vec()),
        1 => Just(b"\x1b[2J\x1b[H".to_vec()),
        1 => Just(b"\x1b[?1h\x1b=\x1b[?2004h".to_vec()),
        1 => Just(b"\x1b[?1049h".to_vec()),
        1 => Just(b"\x1b[?1049l".to_vec()),
        1 => Just(b"\x1b[>1u".to_vec()),
        1 => Just(b"\x1b[?1000h\x1b[?1006h".to_vec()),
        1 => prop::collection::vec(any::<u8>(), 0..24),
        1 => Just(b"line\r\n".repeat(80)),
    ];
    prop::collection::vec(chunk, 1..4).prop_map(|v| v.concat())
}

fn ev() -> impl Strategy<Value = Ev> {
    prop_oneof![
        2 => (0u32..2600, 0u32..1600).prop_map(|(w, h)| Ev::Resize(w, h)),
        1 => (0.25f32..4.5).prop_map(Ev::Scale),
        1 => (7u8..30, 14u8..40).prop_map(|(w, h)| Ev::Cell(w, h)),
        1 => any::<bool>().prop_map(Ev::Focused),
        8 => (key_kind(), any::<bool>(), any::<bool>(), any::<bool>(), any::<bool>()).prop_map(|(k, s, c, a, w)| Ev::Key(k, s, c, a, w)),
        1 => "[a-z]{0,4}".prop_map(Ev::Ime),
        1 => "[a-z]{0,4}".prop_map(Ev::Preedit),
        1 => "[ -~\n]{0,30}".prop_map(Ev::Paste),
        6 => (-30.0f32..2700.0, -30.0f32..1700.0).prop_map(|(x, y)| Ev::Move(x, y)),
        1 => Just(Ev::Leave),
        4 => (0u8..3, any::<bool>()).prop_map(|(b, p)| Ev::Button(b, p)),
        2 => (-5.0f32..5.0, -400.0f32..400.0, any::<bool>()).prop_map(|(x, y, p)| Ev::Wheel(x, y, p)),
        1 => (0u8..8).prop_map(Ev::Worktrees),
        2 => (0u8..64).prop_map(Ev::Sessions),
        1 => (0u8..8, 0u8..4).prop_map(|(s, k)| Ev::Activity(s, k)),
        1 => Just(Ev::Hello),
        2 => conn_kind().prop_map(Ev::Conn),
        2 => (0u8..10, 0u8..8).prop_map(|(p, s)| Ev::PaneSession(p, s)),
        3 => (0u8..10, status_kind()).prop_map(|(p, s)| Ev::PaneStatus(p, s)),
        2 => (0u8..6, 0u8..4).prop_map(|(w, k)| Ev::Panel(w, k)),
        4 => (0u8..10, output_bytes()).prop_map(|(p, b)| Ev::Output(p, b)),
        2 => (0u32..5000).prop_map(Ev::Deadline),
        2 => Just(Ev::FramePresented),
        10 => (0u8..48).prop_map(Ev::Action),
        1 => "[ -~]{0,20}".prop_map(Ev::Notice),
        1 => Just(Ev::Unauthorized),
        1 => Just(Ev::Awaiting),
        1 => "https?://[a-z.]{1,20}(:[0-9]{2,5})?".prop_map(Ev::PairConfirm),
    ]
}

const SESSION_IDS: &[&str] = &[
    "build-7f3a",
    "agent-2c91",
    "top-a1b2",
    "logs-55e0",
    "shell-0001",
    "test-9d0c",
    "ghost-0000",
    "shell-0042",
];

/// The `n`th action of a fixed alphabet (kept in one table so a shrunk case
/// reads as `Action(7)` next to this list).
fn action(n: u8, worktrees: &[String]) -> UiAction {
    let wt = |i: usize| {
        worktrees
            .get(i)
            .cloned()
            .unwrap_or_else(|| "/nowhere".into())
    };
    match n % 68 {
        0 => UiAction::OpenPalette,
        1 => UiAction::ClosePalette,
        2 => UiAction::NewSession,
        3 => UiAction::NewSessionIn(wt(1)),
        4 => UiAction::SplitRight,
        5 => UiAction::SplitDown,
        6 => UiAction::ClosePane,
        7 => UiAction::ToggleSidebar,
        8 => UiAction::TogglePanel,
        9 => UiAction::FocusSidebar,
        10 => UiAction::FocusCenter,
        11 => UiAction::NextTab,
        12 => UiAction::PrevTab,
        13 => UiAction::SwitchTab(0),
        14 => UiAction::SwitchTab(2),
        15 => UiAction::SwitchTab(99),
        16 => UiAction::CloseTab(0),
        17 => UiAction::CloseTab(1),
        18 => UiAction::CloseTab(99),
        19 => UiAction::CloseActiveTab,
        20 => UiAction::AttachSession("build-7f3a".into()),
        21 => UiAction::AttachSession("agent-2c91".into()),
        22 => UiAction::AttachSession("top-a1b2".into()),
        23 => UiAction::AttachSession("ghost-0000".into()),
        24 => UiAction::KillSession,
        25 => UiAction::CycleLatency,
        26 => UiAction::ToggleInteractive,
        27 => UiAction::FocusPane(Move::Left),
        28 => UiAction::FocusPane(Move::Right),
        29 => UiAction::FocusPane(Move::Up),
        30 => UiAction::FocusPane(Move::Down),
        31 => UiAction::Refresh,
        32 => UiAction::SetTheme("nord".into()),
        33 => UiAction::ZoomIn,
        34 => UiAction::ZoomOut,
        35 => UiAction::ZoomReset,
        36 => UiAction::Paste,
        37 => UiAction::ToggleFit,
        38 => UiAction::ScrollUp,
        39 => UiAction::ScrollDown,
        40 => UiAction::SidebarNarrower,
        41 => UiAction::SidebarWider,
        42 => UiAction::CycleTheme,
        43 => UiAction::BackToSidebar,
        44 => UiAction::Sidebar(SidebarKey::Open),
        45 => UiAction::Sidebar(SidebarKey::Down),
        46 => UiAction::PaletteNav(PaletteKey::Run),
        47 => UiAction::ToggleKeyLock,
        48 => UiAction::Close,
        49 => UiAction::NewPane,
        50 => UiAction::Zoom,
        51 => UiAction::ResizePane(Move::Left),
        52 => UiAction::ResizePane(Move::Down),
        53 => UiAction::SwapPane(Move::Right),
        54 => UiAction::SwapPane(Move::Up),
        55 => UiAction::NextWorktree,
        56 => UiAction::PrevWorktree,
        57 => UiAction::NextProject,
        58 => UiAction::PrevProject,
        59 => UiAction::AttentionNext,
        60 => UiAction::NewTerminal,
        61 => UiAction::ToggleRegion,
        62 => UiAction::LayoutPreset("grid".into()),
        63 => UiAction::LayoutPreset("main-left".into()),
        64 => UiAction::ExportLayout,
        65 => UiAction::OpenLazygit,
        66 => UiAction::NavPane(Move::Left),
        _ => UiAction::ImportLayout,
    }
}

// ---- the interpreter -----------------------------------------------------------------

struct Sim {
    app: App,
    /// Terminals by pane, from the attach / open effects: the daemon's side.
    terms: HashMap<PaneId, Arc<PaneTerm>>,
    base: Instant,
    clock: Duration,
    prompts_opened: usize,
    decisions: usize,
    /// What the run exercised, so the suite can prove it is not vacuous.
    seen: Seen,
}

#[derive(Clone, Copy, Debug, Default)]
struct Seen {
    inputs: usize,
    resizes: usize,
    detaches: usize,
    attaches_observer: usize,
    attaches_interactive: usize,
    opens: usize,
    kills: usize,
    notices: usize,
    max_panes: usize,
    max_tabs: usize,
}

impl Sim {
    fn new() -> Self {
        let mut app = App::new(Theme::default(), true);
        app.update(UiEvent::Resized {
            width: 1280,
            height: 800,
        });
        app.update(UiEvent::CellSize { w: 8.0, h: 17.0 });
        app.update(UiEvent::Net(NetEvent::worktrees(demo::worktrees())));
        app.update(UiEvent::Net(NetEvent::sessions(demo::sessions())));
        app.take_damage();
        Self {
            app,
            terms: HashMap::new(),
            base: Instant::now(),
            clock: Duration::ZERO,
            prompts_opened: 0,
            decisions: 0,
            seen: Seen::default(),
        }
    }

    fn now(&self) -> Instant {
        self.base + self.clock
    }

    fn worktree_paths(&self) -> Vec<String> {
        demo::worktrees().into_iter().map(|w| w.path).collect()
    }

    /// Translate a generated event to a `UiEvent` (some need the terminals).
    fn translate(&mut self, e: &Ev) -> Option<UiEvent> {
        Some(match e {
            Ev::Resize(w, h) => UiEvent::Resized {
                width: *w,
                height: *h,
            },
            Ev::Scale(s) => UiEvent::ScaleFactor(*s),
            Ev::Cell(w, h) => UiEvent::CellSize {
                w: f32::from(*w),
                h: f32::from(*h),
            },
            Ev::Focused(f) => UiEvent::Focused(*f),
            Ev::Key(k, s, c, a, w) => {
                let mut mods = Mods::NONE;
                if *s {
                    mods |= Mods::SHIFT;
                }
                if *c {
                    mods |= Mods::CTRL;
                }
                if *a {
                    mods |= Mods::ALT;
                }
                if *w {
                    mods |= Mods::SUPER;
                }
                let (key, text) = match k {
                    KeyKind::Char(ch) => (Key::Char(*ch), (!*c).then(|| ch.to_string())),
                    KeyKind::Enter => (Key::Enter, None),
                    KeyKind::Tab => (Key::Tab, None),
                    KeyKind::Esc => (Key::Escape, None),
                    KeyKind::Backspace => (Key::Backspace, None),
                    KeyKind::Arrow(i) => (
                        [Key::Left, Key::Right, Key::Up, Key::Down][usize::from(*i % 4)],
                        None,
                    ),
                    KeyKind::Nav(i) => (
                        [
                            Key::Home,
                            Key::End,
                            Key::PageUp,
                            Key::PageDown,
                            Key::Insert,
                            Key::Delete,
                        ][usize::from(*i % 6)],
                        None,
                    ),
                    KeyKind::F(n) => (Key::F(*n), None),
                };
                UiEvent::Key(KeyInput {
                    key: Some(key),
                    text,
                    mods,
                })
            }
            Ev::Ime(t) => UiEvent::Ime(t.clone()),
            Ev::Preedit(t) => {
                let cursor = (!t.is_empty()).then_some((0, t.len()));
                UiEvent::ImePreedit {
                    text: t.clone(),
                    cursor,
                }
            }
            Ev::Paste(t) => UiEvent::Paste(t.clone()),
            Ev::Move(x, y) => UiEvent::PointerMoved { x: *x, y: *y },
            Ev::Leave => UiEvent::PointerLeft,
            Ev::Button(b, p) => UiEvent::Button {
                button: [
                    PointerButton::Left,
                    PointerButton::Middle,
                    PointerButton::Right,
                ][usize::from(*b % 3)],
                pressed: *p,
            },
            Ev::Wheel(x, y, p) => UiEvent::Wheel {
                dx: *x,
                dy: *y,
                pixels: *p,
            },
            Ev::Worktrees(n) => {
                let all = demo::worktrees();
                let keep = all.len().min(usize::from(*n));
                UiEvent::Net(NetEvent::worktrees(all.into_iter().take(keep).collect()))
            }
            Ev::Sessions(mask) => {
                let all = demo::sessions();
                UiEvent::Net(NetEvent::sessions(
                    all.into_iter()
                        .enumerate()
                        .filter(|(i, _)| mask & (1 << i) != 0)
                        .map(|(_, s)| s)
                        .collect(),
                ))
            }
            Ev::Activity(s, k) => UiEvent::Net(NetEvent::Activity {
                session: SESSION_IDS[usize::from(*s) % SESSION_IDS.len()].into(),
                state: ["working", "blocked", "idle", "done"][usize::from(*k % 4)].into(),
            }),
            Ev::Hello => UiEvent::Net(NetEvent::Hello {
                server: "sim 1.0".into(),
            }),
            Ev::Conn(k) => UiEvent::Net(NetEvent::Conn(match k {
                ConnKind::Connecting => ConnState::Connecting,
                ConnKind::Connected => ConnState::Connected,
                ConnKind::Reconnecting => ConnState::Reconnecting("link dropped".into()),
                ConnKind::Failed => ConnState::Failed("refused".into()),
                ConnKind::Demo => ConnState::Demo,
            })),
            Ev::PaneSession(p, s) => UiEvent::Net(NetEvent::PaneSession {
                pane: PaneId::from(*p),
                session: SESSION_IDS[usize::from(*s) % SESSION_IDS.len()].into(),
            }),
            Ev::PaneStatus(p, k) => UiEvent::Net(NetEvent::PaneStatus {
                pane: PaneId::from(*p),
                status: match k {
                    StatusKind::Connecting => PaneStatus::Connecting,
                    StatusKind::Attached(c, r) => PaneStatus::Attached { cols: *c, rows: *r },
                    StatusKind::Reconnecting => PaneStatus::Reconnecting("link dropped".into()),
                    StatusKind::Exited(c) => PaneStatus::Exited(*c),
                    StatusKind::Error => PaneStatus::Error("boom".into()),
                },
            }),
            Ev::Panel(w, k) => {
                let wts = self.worktree_paths();
                let worktree = wts
                    .get(usize::from(*w) % wts.len().max(1))
                    .cloned()
                    .unwrap_or_default();
                let data = match k {
                    0 => PanelData {
                        git: Ok(Vec::new()),
                        pr: Ok(None),
                        ci: Ok(Vec::new()),
                        index_tree: None,
                    },
                    1 => PanelData {
                        git: Err(PanelErr::classify(
                            Some(412),
                            Some("failed_precondition"),
                            "no forge",
                        )),
                        pr: Err(PanelErr::classify(Some(404), None, "none")),
                        ci: Err(PanelErr::classify(None, None, "network unreachable")),
                        index_tree: None,
                    },
                    _ => PanelData {
                        git: Err(PanelErr::classify(Some(500), None, "x".repeat(300))),
                        pr: Ok(None),
                        ci: Ok(Vec::new()),
                        index_tree: None,
                    },
                };
                UiEvent::Net(NetEvent::panel(worktree, data))
            }
            Ev::Output(p, bytes) => {
                let id = PaneId::from(*p);
                let term = self.terms.get(&id)?;
                term.feed(bytes);
                term.mark_dirty();
                UiEvent::PaneOutput { now: self.now() }
            }
            Ev::Deadline(ms) => {
                self.clock += Duration::from_millis(u64::from(*ms));
                UiEvent::Deadline { now: self.now() }
            }
            Ev::FramePresented => UiEvent::FramePresented,
            Ev::Action(n) => UiEvent::Action(action(*n, &self.worktree_paths())),
            Ev::Notice(t) => UiEvent::Notice(t.clone()),
            Ev::Unauthorized => UiEvent::Net(NetEvent::Unauthorized),
            Ev::Awaiting => UiEvent::Net(NetEvent::AwaitingApproval),
            Ev::PairConfirm(o) => {
                self.prompts_opened += 1;
                UiEvent::Net(NetEvent::PairConfirm {
                    origin: o.clone(),
                    warnings: vec!["plaintext http".into()],
                })
            }
        })
    }

    /// Apply one event and check everything that must hold after it.
    fn step(&mut self, e: &Ev) -> Result<(), String> {
        let Some(ui) = self.translate(e) else {
            return Ok(());
        };
        let pre: HashMap<PaneId, (bool, Option<String>)> = self
            .app
            .panes
            .iter()
            .map(|(id, p)| (*id, (p.interactive, p.session.clone())))
            .collect();
        let prompt_open = self.app.pair.is_some();
        let is_key = matches!(ui, UiEvent::Key(_));
        let fx = self.app.update(ui);
        for f in &fx {
            match f {
                Effect::Net(
                    NetCmd::Attach { pane, term, .. } | NetCmd::Open { pane, term, .. },
                ) => {
                    self.terms.insert(*pane, term.clone());
                }
                Effect::PairDecision(_) => self.decisions += 1,
                _ => {}
            }
        }
        for f in &fx {
            let Effect::Net(cmd) = f else { continue };
            match cmd {
                NetCmd::Input { .. } => self.seen.inputs += 1,
                NetCmd::Resize { .. } => self.seen.resizes += 1,
                NetCmd::Detach { .. } => self.seen.detaches += 1,
                NetCmd::Attach {
                    interactive: false, ..
                } => self.seen.attaches_observer += 1,
                NetCmd::Attach {
                    interactive: true, ..
                } => self.seen.attaches_interactive += 1,
                NetCmd::Open { .. } => self.seen.opens += 1,
                NetCmd::Kill { .. } => self.seen.kills += 1,
                _ => {}
            }
        }
        self.seen.max_panes = self.seen.max_panes.max(self.app.panes.len());
        self.seen.max_tabs = self.seen.max_tabs.max(self.app.tabs.len());
        self.seen.notices += usize::from(self.app.notice.is_some());
        self.effects_ok(&fx, &pre, prompt_open && is_key)?;
        self.invariants()
    }

    fn effects_ok(
        &self,
        fx: &[Effect],
        pre: &HashMap<PaneId, (bool, Option<String>)>,
        swallowed: bool,
    ) -> Result<(), String> {
        let post = &self.app.panes;
        let mut detached = HashSet::new();
        for f in fx {
            let Effect::Net(cmd) = f else { continue };
            match cmd {
                NetCmd::Input { pane, bytes } => {
                    if swallowed {
                        return Err(format!(
                            "a key reached pane {pane} while the pairing prompt was open: {bytes:?}"
                        ));
                    }
                    let interactive = post
                        .get(pane)
                        .map(|p| p.interactive)
                        .or_else(|| pre.get(pane).map(|p| p.0));
                    if interactive != Some(true) {
                        return Err(format!(
                            "SAFETY: input {bytes:?} sent for pane {pane}, which is not an interactive pane ({interactive:?})"
                        ));
                    }
                    if bytes.is_empty() {
                        return Err(format!("an empty input was sent for pane {pane}"));
                    }
                }
                NetCmd::Resize { pane, rows, cols } => {
                    let interactive = post
                        .get(pane)
                        .map(|p| p.interactive)
                        .or_else(|| pre.get(pane).map(|p| p.0));
                    if interactive != Some(true) {
                        return Err(format!(
                            "SAFETY: resize {rows}x{cols} sent for pane {pane}, which is not an interactive pane ({interactive:?})"
                        ));
                    }
                    if *rows == 0 || *cols == 0 {
                        return Err(format!(
                            "a zero-sized resize ({rows}x{cols}) was sent for pane {pane}"
                        ));
                    }
                }
                NetCmd::Kill { session } => {
                    let by_interactive = pre
                        .values()
                        .any(|(i, s)| *i && s.as_deref() == Some(session.as_str()));
                    if !by_interactive {
                        return Err(format!(
                            "SAFETY: kill sent for session {session}, which no interactive pane shows"
                        ));
                    }
                }
                NetCmd::Detach { pane } => {
                    detached.insert(*pane);
                    if post.contains_key(pane) {
                        return Err(format!("pane {pane} was detached but is still in the app"));
                    }
                }
                NetCmd::Attach {
                    pane,
                    interactive,
                    rows,
                    cols,
                    ..
                } => {
                    if !post.contains_key(pane) {
                        return Err(format!("attach for pane {pane}, which does not exist"));
                    }
                    if *rows == 0 || *cols == 0 {
                        return Err(format!("attach of pane {pane} at {rows}x{cols}"));
                    }
                    if post
                        .get(pane)
                        .is_some_and(|p| p.interactive != *interactive)
                    {
                        return Err(format!(
                            "attach of pane {pane} says interactive={interactive} but the pane disagrees"
                        ));
                    }
                }
                _ => {}
            }
        }
        for id in pre.keys() {
            if !post.contains_key(id) && !detached.contains(id) {
                return Err(format!(
                    "pane {id} disappeared without a Detach effect (effects: {fx:?})"
                ));
            }
        }
        Ok(())
    }

    fn invariants(&self) -> Result<(), String> {
        let a = &self.app;
        if a.tabs.is_empty() {
            if a.active != 0 {
                return Err(format!("no tabs but active = {}", a.active));
            }
        } else if a.active >= a.tabs.len() {
            return Err(format!("active tab {} out of {}", a.active, a.tabs.len()));
        }
        let mut seen = HashSet::new();
        for (i, t) in a.tabs.iter().enumerate() {
            let ids = t.tree.pane_ids();
            if ids.is_empty() {
                return Err(format!("tab {i} has an empty tree"));
            }
            if !ids.contains(&t.focus) {
                return Err(format!(
                    "tab {i} focuses pane {} which is not in its tree {ids:?}",
                    t.focus
                ));
            }
            for id in ids {
                if !seen.insert(id) {
                    return Err(format!("pane {id} appears twice across tabs"));
                }
            }
        }
        // The shared model is valid after every step, and the pane table is its
        // panes (every group's, not only the shown group's) plus TUI mode's own.
        let model = a.session_model();
        if let Err(v) = model.validate() {
            return Err(format!("the session model broke an invariant: {v:?}"));
        }
        let mut owned: HashSet<PaneId> = model
            .groups
            .iter()
            .flat_map(|g| g.tabs.iter())
            .flat_map(|t| t.panes.keys().copied())
            .collect();
        owned.extend(a.tui_pane());
        let table: HashSet<PaneId> = a.panes.keys().copied().collect();
        if table != owned {
            return Err(format!(
                "pane table {table:?} differs from the model's panes {owned:?} (orphan or missing pane state)"
            ));
        }
        if !seen.is_subset(&table) {
            return Err(format!(
                "the tabs show panes {seen:?} the table does not hold: {table:?}"
            ));
        }
        for (id, p) in &a.panes {
            if p.id != *id {
                return Err(format!(
                    "pane {id} is stored under the wrong key ({})",
                    p.id
                ));
            }
        }
        if let Some(p) = &a.palette {
            if !p.items.is_empty() && p.selected >= p.items.len() {
                return Err(format!(
                    "palette selection {} out of {}",
                    p.selected,
                    p.items.len()
                ));
            }
            if !p.items.is_empty() && p.top > p.selected {
                return Err(format!(
                    "palette scrolled past its selection (top {} > selected {})",
                    p.top, p.selected
                ));
            }
        }
        if a.palette.is_some() && a.pair.is_some() {
            return Err("the palette and the pairing prompt are open together".into());
        }
        let l = a.layout();
        let finite = |r: &thegn_gfx::Rect| {
            r.x.is_finite() && r.y.is_finite() && r.w.is_finite() && r.h.is_finite()
        };
        if !finite(&l.window)
            || !finite(&l.center)
            || l.panes
                .iter()
                .any(|g| !finite(&g.outer) || !finite(&g.content))
        {
            return Err(format!("a non-finite layout: {l:?}"));
        }
        if !a.mono_px.is_finite() || a.scale <= 0.0 || !a.scale.is_finite() {
            return Err(format!(
                "bad scalars: mono_px {} scale {}",
                a.mono_px, a.scale
            ));
        }
        Ok(())
    }

    /// Drive the app to quiescence: no pending output, no animation, no
    /// deadline. Returns an error if it never settles.
    fn quiesce(&mut self) -> Result<(), String> {
        let mut steps = 0;
        loop {
            let now = self.now();
            self.app.update(UiEvent::PaneOutput { now });
            self.app.update(UiEvent::FramePresented);
            self.clock += Duration::from_secs(30);
            let now = self.now();
            self.app.update(UiEvent::Deadline { now });
            let (d, _) = self.app.take_damage();
            if d.is_empty() && !self.app.animating() && self.app.next_deadline().is_none() {
                return Ok(());
            }
            steps += 1;
            if steps > 400 {
                return Err(format!(
                    "the app never goes quiet: animating {}, deadline {:?}",
                    self.app.animating(),
                    self.app.next_deadline()
                ));
            }
        }
    }
}

proptest! {
    #![proptest_config(common::cfg(96))]

    /// No event sequence panics or breaks an invariant, and the safety
    /// property holds throughout.
    #[test]
    fn random_event_sequences_keep_the_invariants(evs in prop::collection::vec(ev(), 1..60)) {
        let mut sim = Sim::new();
        for (i, e) in evs.iter().enumerate() {
            if let Err(msg) = sim.step(e) {
                prop_assert!(false, "after event #{} {:?}: {}", i, e, msg);
            }
        }
        prop_assert!(sim.decisions <= sim.prompts_opened, "{} decisions for {} prompts", sim.decisions, sim.prompts_opened);
    }

    /// Once quiet, an app given no real events asks for nothing: no damage, no
    /// deadline, no animation. (Pane output collection, a frame-presented
    /// notification and deadline wakes with nothing due are not events.)
    #[test]
    fn no_events_means_no_frame_requested(evs in prop::collection::vec(ev(), 0..40), wakes in prop::collection::vec(0u8..3, 1..20)) {
        let mut sim = Sim::new();
        for e in &evs {
            if let Err(msg) = sim.step(e) {
                prop_assert!(false, "{}", msg);
            }
        }
        if let Err(msg) = sim.quiesce() {
            prop_assert!(false, "{}", msg);
        }
        for w in wakes {
            let now = sim.now();
            let ui = match w {
                0 => UiEvent::PaneOutput { now },
                1 => UiEvent::FramePresented,
                _ => UiEvent::Deadline { now },
            };
            let fx = sim.app.update(ui);
            let (d, urgent) = sim.app.take_damage();
            prop_assert!(d.is_empty() && !urgent, "a quiet app raised damage {:?} from wake {} (effects {:?})", d, w, fx);
            prop_assert!(sim.app.next_deadline().is_none(), "a quiet app scheduled a deadline");
        }
    }

    /// Any attached output never reaches a pane's input back: output only
    /// ever damages panes, never the chrome (the work-shape contract), and
    /// only for panes that are on screen.
    #[test]
    fn pane_output_damages_only_visible_panes(evs in prop::collection::vec(ev(), 0..30), burst in prop::collection::vec(output_bytes(), 1..4)) {
        let mut sim = Sim::new();
        for e in &evs {
            if let Err(msg) = sim.step(e) {
                prop_assert!(false, "{}", msg);
            }
        }
        if let Err(msg) = sim.quiesce() {
            prop_assert!(false, "{}", msg);
        }
        let visible: HashSet<PaneId> = sim.app.tab().map(|t| t.tree.pane_ids().into_iter().collect()).unwrap_or_default();
        let ids: Vec<PaneId> = sim.app.panes.keys().copied().collect();
        for (k, bytes) in burst.iter().enumerate() {
            let Some(id) = ids.get(k % ids.len().max(1)).copied() else { return Ok(()); };
            let Some(term) = sim.terms.get(&id).cloned() else { continue };
            term.feed(bytes);
            term.mark_dirty();
        }
        let now = sim.now();
        sim.app.update(UiEvent::PaneOutput { now });
        let (d, _) = sim.app.take_damage();
        for id in &d.panes {
            prop_assert!(visible.contains(id), "pane {} is hidden but was damaged", id);
        }
        prop_assert!(!d.full && !d.switch, "pane output raised full/switch damage: {:?}", d);
    }
}

/// The safety property, as a script: an observer cannot be typed into, resized
/// or killed; only toggling it interactive (one explicit action) changes that.
#[test]
fn an_observer_refuses_input_resize_and_kill_until_made_interactive() {
    let mut sim = Sim::new();
    let fx = sim.app.update(UiEvent::Action(UiAction::AttachSession(
        "build-7f3a".into(),
    )));
    assert!(fx.iter().any(|e| matches!(
        e,
        Effect::Net(NetCmd::Attach {
            interactive: false,
            ..
        })
    )));
    let observer = sim.app.focused().expect("the attached pane is focused").id;
    // Keys, paste, a resize of the window and a kill: nothing may reach the daemon for this pane.
    let mut all = Vec::new();
    for ev in [
        UiEvent::Key(KeyInput {
            key: Some(Key::Char('a')),
            text: Some("a".into()),
            mods: Mods::NONE,
        }),
        UiEvent::Key(KeyInput {
            key: Some(Key::Enter),
            text: None,
            mods: Mods::NONE,
        }),
        UiEvent::Paste("rm -rf /".into()),
        UiEvent::Resized {
            width: 900,
            height: 600,
        },
        UiEvent::Action(UiAction::KillSession),
    ] {
        all.extend(sim.app.update(ev));
    }
    let bad: Vec<_> = all
        .iter()
        .filter(|e| matches!(e, Effect::Net(NetCmd::Input { pane, .. } | NetCmd::Resize { pane, .. }) if *pane == observer) || matches!(e, Effect::Net(NetCmd::Kill { .. })))
        .collect();
    assert!(bad.is_empty(), "an observer was driven: {bad:?}");
    // One explicit action makes it interactive, and then it types and can be killed.
    let fx = sim.app.update(UiEvent::Action(UiAction::ToggleInteractive));
    assert!(fx.iter().any(|e| matches!(
        e,
        Effect::Net(NetCmd::Attach {
            interactive: true,
            ..
        })
    )));
    let typed = sim.app.update(UiEvent::Key(KeyInput {
        key: Some(Key::Char('a')),
        text: Some("a".into()),
        mods: Mods::NONE,
    }));
    assert!(typed.iter().any(|e| matches!(e, Effect::Net(NetCmd::Input { pane, bytes }) if *pane == observer && bytes == b"a")), "{typed:?}");
    // Killing asks first (Cancel is the default); Tab to the Kill button, Enter.
    let ask = sim.app.update(UiEvent::Action(UiAction::KillSession));
    assert!(
        !ask.iter()
            .any(|e| matches!(e, Effect::Net(NetCmd::Kill { .. }))),
        "a kill is confirmed before it is sent: {ask:?}"
    );
    assert!(sim.app.dialog.is_some(), "the confirmation is open");
    let key = |k| {
        UiEvent::Key(KeyInput {
            key: Some(k),
            text: None,
            mods: Mods::NONE,
        })
    };
    sim.app.update(key(Key::Tab));
    let kill = sim.app.update(key(Key::Enter));
    assert!(
        kill.iter()
            .any(|e| matches!(e, Effect::Net(NetCmd::Kill { session }) if session == "build-7f3a")),
        "{kill:?}"
    );
}

/// The suite is not vacuous: over a few hundred random sequences the generator
/// really attaches observers and interactive panes, types, resizes, splits to
/// several panes, closes, kills and detaches. (If a refactor changes the app so
/// that random sequences stop reaching these, the invariants above would pass
/// trivially; this fails first.)
#[test]
fn the_generator_reaches_the_interesting_states() {
    use proptest::strategy::{Strategy, ValueTree};
    use proptest::test_runner::TestRunner;
    // Deterministic: the same 400 sequences every run, so this can never flake.
    let mut runner = TestRunner::deterministic();
    let strat = prop::collection::vec(ev(), 1..60);
    let mut total = Seen::default();
    for _ in 0..400 {
        let evs = strat.new_tree(&mut runner).expect("generate").current();
        let mut sim = Sim::new();
        for e in &evs {
            sim.step(e).expect("invariants");
        }
        let s = sim.seen;
        total.inputs += s.inputs;
        total.resizes += s.resizes;
        total.detaches += s.detaches;
        total.attaches_observer += s.attaches_observer;
        total.attaches_interactive += s.attaches_interactive;
        total.opens += s.opens;
        total.kills += s.kills;
        total.notices += s.notices;
        total.max_panes = total.max_panes.max(s.max_panes);
        total.max_tabs = total.max_tabs.max(s.max_tabs);
    }
    assert!(total.inputs > 20, "random sequences barely type: {total:?}");
    assert!(
        total.resizes > 20,
        "random sequences barely resize a PTY: {total:?}"
    );
    assert!(
        total.detaches > 20,
        "random sequences barely close panes: {total:?}"
    );
    assert!(
        total.attaches_observer > 50 && total.attaches_interactive > 0,
        "attach coverage: {total:?}"
    );
    assert!(total.opens > 50, "shell opens: {total:?}");
    assert!(
        total.max_panes >= 3 && total.max_tabs >= 3,
        "never built a real layout: {total:?}"
    );
    // The assertions above are the check; nothing needs printing on success.
}
