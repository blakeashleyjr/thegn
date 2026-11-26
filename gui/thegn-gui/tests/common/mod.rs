//! Fixtures shared by the integration tests: the app, view and a real text
//! system wired the way the shell wires them, a scripted demo session feeder,
//! the CPU renderer and PNG helpers.
//!
//! Everything here goes through the PUBLIC surface (`App::update`,
//! `View::{full,incremental}`, `demo::script_for`), so a refactor of the
//! internals does not break the tests; a change to the contract does.

#![allow(dead_code)]
// Harness output (recorded-golden paths, copy failures) goes to stderr on
// purpose: it is what a developer reads when a golden is re-recorded.
#![allow(clippy::disallowed_macros)]
// `from_scratch` reads as "this app, rebuilt from scratch", not a conversion.
#![allow(clippy::wrong_self_convention)]

use std::path::PathBuf;

use proptest::test_runner::Config as ProptestConfig;
use thegn_gfx::cpu::{CpuFrame, CpuRenderer};
use thegn_gfx::pacing::Instant;
use thegn_gfx::{CosmicText, GlyphAtlas, Scene};
use thegn_gui::actions::UiAction;
use thegn_gui::app::{App, Effect, UiEvent};
use thegn_gui::demo;
use thegn_gui::net::{ConnState, NetCmd, NetEvent, PaneId, PaneStatus, PaneTerm, PanelData};
use thegn_gui::theme::Theme;
use thegn_gui::view::{StatusFacts, View};
use thegn_ui_core::render_plan::{RenderPlan, plan};

use std::sync::Arc;

/// Proptest configuration with `default_cases` unless `PROPTEST_CASES` says
/// otherwise (a config built with `with_cases` ignores the variable, which
/// would make the nightly "many cases" run a no-op).
pub fn cfg(default_cases: u32) -> ProptestConfig {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default_cases);
    ProptestConfig {
        cases,
        max_shrink_iters: 4096,
        max_global_rejects: 1_000_000,
        ..ProptestConfig::default()
    }
}

pub mod geometry;
pub mod surface_scenes;

/// The repository's `target/` directory, where the coordinator looks for
/// screenshots (`target/gui-shots/`). Resolved from the manifest dir:
/// `<repo>/gui/thegn-gui` -> `<repo>/target`.
pub fn repo_target() -> PathBuf {
    PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR")
            .unwrap_or_else(|_| env!("CARGO_MANIFEST_DIR").to_string()),
    )
    .join("../../target")
}

/// An app, its view and a text system, driven the way `shell.rs` drives them.
pub struct Rig {
    pub app: App,
    pub view: View,
    pub text: CosmicText,
    pub atlas: GlyphAtlas,
    pub scene: Scene,
    pub facts: StatusFacts,
    pub size: (u32, u32),
    pub scale: f32,
    /// Every pane's terminal, from the `Attach` / `Open` effects, so tests can
    /// play the daemon.
    pub terms: Vec<(PaneId, Arc<PaneTerm>)>,
    next_shell: u32,
}

impl Rig {
    /// A demo-mode app (worktrees and sessions loaded, nothing attached).
    pub fn new(width: u32, height: u32, scale: f32) -> Self {
        let mut text = CosmicText::new();
        let mut app = App::new(Theme::default(), true);
        let mut view = View::new(scale, &app.theme);
        let cell = view.cell_size(&mut text);
        app.update(UiEvent::ScaleFactor(scale));
        app.update(UiEvent::Resized { width, height });
        app.update(UiEvent::CellSize {
            w: cell.0,
            h: cell.1,
        });
        // What the demo driver announces on start (`demo::run`).
        app.update(UiEvent::Net(NetEvent::Conn(ConnState::Demo)));
        app.update(UiEvent::Net(NetEvent::Hello {
            server: "demo (no daemon)".into(),
        }));
        app.update(UiEvent::Net(NetEvent::worktrees(demo::worktrees())));
        app.update(UiEvent::Net(NetEvent::sessions(demo::sessions())));
        app.update(UiEvent::Net(NetEvent::Activity {
            session: "agent-2c91".into(),
            state: "working".into(),
        }));
        Self {
            app,
            view,
            text,
            atlas: GlyphAtlas::default(),
            scene: Scene::new(),
            facts: StatusFacts::default(),
            size: (width, height),
            scale,
            terms: Vec::new(),
            next_shell: 2,
        }
    }

    /// Apply an event and honour the effects a shell must honour for the
    /// scene to stay right (font size changes); returns them all.
    pub fn update(&mut self, ev: UiEvent) -> Vec<Effect> {
        let fx = self.app.update(ev);
        for e in &fx {
            match e {
                Effect::SetFontPx(px) => {
                    self.view.set_font_px(&mut self.text, *px);
                    let c = self.view.cell_size(&mut self.text);
                    self.app.update(UiEvent::CellSize { w: c.0, h: c.1 });
                }
                Effect::Net(
                    NetCmd::Attach { pane, term, .. } | NetCmd::Open { pane, term, .. },
                ) => {
                    self.terms.retain(|(p, _)| p != pane);
                    self.terms.push((*pane, term.clone()));
                }
                _ => {}
            }
        }
        fx
    }

    /// Run an action.
    pub fn act(&mut self, a: UiAction) -> Vec<Effect> {
        self.update(UiEvent::Action(a))
    }

    /// Resize the window.
    pub fn resize(&mut self, width: u32, height: u32) {
        self.size = (width, height);
        self.update(UiEvent::Resized { width, height });
    }

    /// One frame the way the shell runs one: collect output, plan from the
    /// app's damage, drive the view. Returns the plan taken.
    pub fn frame(&mut self) -> RenderPlan {
        self.app.update(UiEvent::PaneOutput {
            now: Instant::now(),
        });
        let (d, _) = self.app.take_damage();
        let p = if d.is_empty() {
            RenderPlan::Skip
        } else {
            plan(&d, &self.app.overlays())
        };
        match &p {
            RenderPlan::Skip => {}
            RenderPlan::Full => self.view.full(
                &self.app,
                &self.facts,
                &mut self.text,
                &mut self.atlas,
                &mut self.scene,
            ),
            RenderPlan::Incremental {
                panes,
                bars,
                statusbar,
                sidebar,
            } => self.view.incremental(
                &self.app,
                &self.facts,
                panes,
                *bars,
                *statusbar,
                *sidebar,
                &mut self.text,
                &mut self.atlas,
                &mut self.scene,
            ),
        }
        p
    }

    /// Frames until the plan is `Skip` (animations settle); at most `max`.
    ///
    /// The harness steps no clock, so a fade that began an instant ago would
    /// be captured at opacity 0 (an open palette drawing nothing). Landing the
    /// chrome motion first makes every capture the state after the animation,
    /// for every scene, without any scene having to ask for reduced motion.
    pub fn settle(&mut self, max: usize) {
        self.app.land_motion();
        for _ in 0..max {
            if self.frame() == RenderPlan::Skip {
                return;
            }
        }
    }

    /// The same app state drawn by a brand-new view, scene, atlas and text
    /// system with a `Full` frame: what the retained scene must equal.
    pub fn from_scratch(&self) -> CpuFrame {
        let mut text = CosmicText::new();
        let mut atlas = GlyphAtlas::default();
        let mut scene = Scene::new();
        let mut view = View::new(self.scale, &self.app.theme);
        view.set_font_px(&mut text, self.app.mono_px);
        view.full(&self.app, &self.facts, &mut text, &mut atlas, &mut scene);
        CpuRenderer::new().render(&scene, &atlas, self.app.theme.bg0, self.size)
    }

    /// Panic unless an open overlay (modal, menu, toast) is really in the
    /// scene: a list above the pane layers with content at visible opacity.
    ///
    /// The blank-modal bug (an overlay captured at opacity 0) looked like a
    /// passing golden; this is the guard. A no-op while nothing is open.
    pub fn assert_overlay_drawn(&self) {
        if !self.app.overlays().layers {
            return;
        }
        let drawn = self.scene.lists().any(|(_, l)| {
            l.z >= thegn_gui::ui::tokens::z::MENU
                && l.opacity > 0.5
                && !(l.quads().is_empty() && l.glyphs().is_empty())
        });
        assert!(
            drawn,
            "an overlay is open but no list above the panes draws anything visible \
             (opacity 0 or empty): the capture is of a blank modal\n{}",
            self.scene.dump()
        );
    }

    /// The scene through the software renderer, over the theme's background.
    pub fn cpu(&self) -> CpuFrame {
        self.assert_overlay_drawn();
        CpuRenderer::new().render(&self.scene, &self.atlas, self.app.theme.bg0, self.size)
    }

    // ---- playing the daemon -------------------------------------------------

    /// The terminal of `pane`.
    pub fn term(&self, pane: PaneId) -> Arc<PaneTerm> {
        self.terms
            .iter()
            .find(|(p, _)| *p == pane)
            .map(|(_, t)| t.clone())
            .unwrap_or_else(|| panic!("no terminal for pane {pane}"))
    }

    /// Output as a daemon would deliver it.
    pub fn output(&mut self, pane: PaneId, bytes: &[u8]) {
        let t = self.term(pane);
        t.feed(bytes);
        t.mark_dirty();
    }

    /// Attach a demo session as an observer, play its script (`steps` timer
    /// ticks, no sleeping) and report the attach: what the demo driver does.
    pub fn attach_demo(&mut self, session: &str, steps: usize) -> PaneId {
        let fx = self.act(UiAction::AttachSession(session.into()));
        let Some((pane, term)) = fx.iter().find_map(|e| match e {
            Effect::Net(NetCmd::Attach { pane, term, .. }) => Some((*pane, term.clone())),
            _ => None,
        }) else {
            // Already shown: the app switches to that tab and attaches nothing.
            return self
                .app
                .panes
                .values()
                .find(|p| p.session.as_deref() == Some(session))
                .map(|p| p.id)
                .unwrap_or_else(|| {
                    panic!(
                        "attaching {session} produced no Attach effect and no pane shows it: {fx:?}"
                    )
                });
        };
        let cwd = demo::sessions()
            .iter()
            .find(|s| s.id == session)
            .and_then(|s| s.cwd.clone())
            .unwrap_or_default();
        play(&term, &mut *demo::script_for(session, &cwd), steps);
        let (rows, cols) = term.size();
        self.update(UiEvent::Net(NetEvent::PaneStatus {
            pane,
            status: PaneStatus::Attached { cols, rows },
        }));
        pane
    }

    /// Split (or open) a demo shell the way the demo driver answers `Open`:
    /// a prompt, a resolved session id, an attached status.
    pub fn open_demo_shell(&mut self, action: UiAction) -> PaneId {
        let fx = self.act(action);
        let (pane, term, worktree) = fx
            .iter()
            .find_map(|e| match e {
                Effect::Net(NetCmd::Open {
                    pane,
                    term,
                    worktree,
                    ..
                }) => Some((*pane, term.clone(), worktree.clone())),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no Open effect: {fx:?}"));
        let id = format!("shell-{:04}", self.next_shell);
        self.next_shell += 1;
        play(
            &term,
            &mut *demo::script_for(&id, &worktree.unwrap_or_default()),
            0,
        );
        let (rows, cols) = term.size();
        self.update(UiEvent::Net(NetEvent::PaneSession { pane, session: id }));
        self.update(UiEvent::Net(NetEvent::PaneStatus {
            pane,
            status: PaneStatus::Attached { cols, rows },
        }));
        pane
    }
}

/// Type `text` as key presses (palette query, sidebar search…).
pub fn type_text(r: &mut Rig, text: &str) {
    for c in text.chars() {
        r.update(UiEvent::Key(thegn_gui::app::KeyInput {
            key: Some(thegn_term::input::Key::Char(c)),
            text: Some(c.to_string()),
            mods: thegn_term::input::Mods::NONE,
        }));
    }
}

/// The right panel's facts as the demo driver serves them for `merry-stream`.
pub fn panel_ready() -> PanelData {
    use thegn_gui::net::{CiRun, GitFile, PrInfo};
    let file = |code: &str, path: &str| GitFile {
        code: code.into(),
        path: path.into(),
        blob: format!("demo-blob-{path}"),
    };
    PanelData {
        git: Ok(vec![
            file(" M", "gui/thegn-gui/src/app.rs"),
            file(" M", "gui/thegn-gui/src/view.rs"),
            file("A ", "gui/thegn-gui/src/layout.rs"),
            file("??", "gui/web/index.html"),
        ]),
        pr: Ok(Some(PrInfo {
            number: 2171,
            title: "feat(gui): native client shell".into(),
            state: "OPEN".into(),
            draft: true,
        })),
        index_tree: Some("1f2e3d4c".into()),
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
    }
}

/// Every panel part failing differently: not configured (412), none (404), unavailable.
pub fn panel_errors() -> PanelData {
    use thegn_gui::net::PanelErr;
    PanelData {
        git: Err(PanelErr::classify(
            None,
            None,
            "connection refused (os error 111) while asking git.status",
        )),
        pr: Err(PanelErr::classify(
            Some(412),
            Some("failed_precondition"),
            "pr.status: no forge configured",
        )),
        ci: Err(PanelErr::classify(Some(404), Some("not_found"), "no runs")),
        index_tree: None,
    }
}

/// Feed a script's start and its first `steps` chunks (the clock is not
/// consulted: a step's delay is the driver's business).
pub fn play(term: &PaneTerm, script: &mut dyn demo::Script, steps: usize) {
    term.feed(&script.start());
    for _ in 0..steps {
        match script.step() {
            Some((bytes, _delay)) => term.feed(&bytes),
            None => break,
        }
    }
    term.mark_dirty();
}

// ---- named app states ------------------------------------------------------------

/// States the pixel goldens and the GPU-vs-CPU comparison share: each drives a
/// fresh demo rig through its public event surface.
pub mod scenes {
    use super::{Rig, panel_errors, panel_ready, type_text};
    use thegn_gui::actions::UiAction;
    use thegn_gui::app::UiEvent;
    use thegn_gui::net::{ConnState, NetEvent, PaneStatus, PanelData};

    fn panel(r: &mut Rig, worktree_dir: &str, data: PanelData) {
        let path = thegn_gui::demo::worktrees()
            .into_iter()
            .find(|w| w.path.ends_with(worktree_dir))
            .expect("demo worktree")
            .path;
        r.update(UiEvent::Net(NetEvent::panel(path, data)));
    }

    pub fn empty(_: &mut Rig) {}

    pub fn one_pane(r: &mut Rig) {
        r.attach_demo("build-7f3a", 14);
        panel(r, "thegn/merry-stream", panel_ready());
    }

    pub fn two_panes_accessibility(r: &mut Rig) {
        let observer = r.attach_demo("build-7f3a", 0);
        let interactive = r.open_demo_shell(UiAction::SplitRight);
        r.output(observer, b"\r\nobserver-pane-marker\r\n");
        r.output(interactive, b"\r\ninteractive-pane-marker\r\n");
    }

    pub fn one_pane_high_contrast(r: &mut Rig) {
        one_pane(r);
        r.app.theme = r.app.theme.high_contrast();
    }

    pub fn touch_accessory_row(r: &mut Rig) {
        r.attach_demo("build-7f3a", 14);
        r.act(UiAction::ToggleInteractive);
        r.update(UiEvent::TouchDevice(true));
        assert!(r.app.touch_accessory_visible());
    }

    pub fn three_panes(r: &mut Rig) {
        let build = r.attach_demo("build-7f3a", 20);
        let right = r.open_demo_shell(UiAction::SplitRight);
        let below = r.open_demo_shell(UiAction::SplitDown);
        r.output(right, b"ls\r\n\x1b[1;34mcrates\x1b[0m  \x1b[1;34mdocs\x1b[0m  \x1b[1;34mgui\x1b[0m  Cargo.toml  justfile  README.md\r\n\x1b[1;36mmerry-stream\x1b[0m \x1b[1;35m\xe2\x9d\xaf\x1b[0m ");
        r.output(below, b"git status -sb\r\n## tg/merry-stream...origin/main [ahead 3]\r\n M gui/thegn-gui/src/app.rs\r\n?? gui/web/index.html\r\n\x1b[1;36mmerry-stream\x1b[0m \x1b[1;35m\xe2\x9d\xaf\x1b[0m ");
        assert_eq!(r.app.tab().map(|t| t.tree.pane_ids().len()), Some(3));
        assert!(r.app.panes[&build].fit_grid);
        panel(r, "thegn/merry-stream", panel_ready());
    }

    pub fn palette(r: &mut Rig) {
        r.attach_demo("agent-2c91", 60);
        r.act(UiAction::OpenPalette);
        type_text(r, "spl");
        assert!(
            r.app.palette.as_ref().is_some_and(|p| !p.items.is_empty()),
            "the filter matched nothing"
        );
    }

    pub fn palette_detach(r: &mut Rig) {
        r.act(UiAction::OpenPalette);
        type_text(r, "detach");
        // "Close pane (detach)" ranks above it for this query: step to it.
        let at = r
            .app
            .palette
            .as_ref()
            .and_then(|p| p.items.iter().position(|i| i.action == UiAction::Detach))
            .expect("the palette offers detach");
        for _ in 0..at {
            r.update(UiEvent::Key(thegn_gui::app::KeyInput {
                key: Some(thegn_term::input::Key::Down),
                text: None,
                mods: thegn_term::input::Mods::NONE,
            }));
        }
    }

    pub fn sidebar_hidden(r: &mut Rig) {
        r.attach_demo("build-7f3a", 14);
        panel(r, "thegn/merry-stream", panel_ready());
        r.act(UiAction::ToggleSidebar);
    }

    pub fn panel_hidden(r: &mut Rig) {
        r.attach_demo("build-7f3a", 14);
        r.act(UiAction::TogglePanel);
    }

    /// `top` runs in a 100x30 PTY: wider than the pane at 1x, so the grid shrinks to fit.
    pub fn observer_fit(r: &mut Rig) {
        let p = r.attach_demo("top-a1b2", 3);
        assert!(
            !r.app.panes[&p].interactive,
            "a session the GUI did not open attaches as an observer"
        );
    }

    pub fn scrolled(r: &mut Rig) {
        let p = r.attach_demo("logs-55e0", 80);
        r.output(
            p,
            &b"\x1b[32mINFO\x1b[0m thegn::daemon: heartbeat\r\n".repeat(120),
        );
        r.frame();
        r.act(UiAction::ScrollUp);
        r.act(UiAction::ScrollUp);
        assert!(r.app.panes[&p].scrolled > 0, "the pane did not scroll back");
    }

    /// The pixel at the middle of cell `(col, row)` of the first pane's grid.
    fn cell_px(r: &Rig, col: u16, row: u16) -> (f32, f32) {
        let c = r.app.layout().panes[0].content;
        let (cw, ch) = r.app.cell;
        (
            c.x + f32::from(col) * cw + cw / 2.0,
            c.y + f32::from(row) * ch + ch / 2.0,
        )
    }

    fn shell_with(r: &mut Rig, text: &[u8]) -> thegn_ui_core::PaneId {
        let p = r.open_demo_shell(UiAction::NewSession);
        let mut bytes = b"\x1b[2J\x1b[H".to_vec();
        bytes.extend_from_slice(text);
        r.output(p, &bytes);
        r.frame();
        p
    }

    fn pointer(r: &mut Rig, (x, y): (f32, f32)) {
        r.update(UiEvent::PointerMoved { x, y });
    }

    fn button(r: &mut Rig, pressed: bool) {
        r.update(UiEvent::Button {
            button: thegn_gui::app::PointerButton::Left,
            pressed,
        });
    }

    /// A drag-selected span across two lines.
    pub fn selection(r: &mut Rig) {
        shell_with(
            r,
            b"hello selected world\r\nsecond line of text\r\nthird line\r\n",
        );
        let from = cell_px(r, 6, 0);
        pointer(r, from);
        button(r, true);
        let to = cell_px(r, 12, 1);
        pointer(r, to);
        button(r, false);
        r.frame();
    }

    /// The search overlay with several matches: the current one distinct.
    pub fn search_open(r: &mut Rig) {
        shell_with(
            r,
            b"alpha needle beta\r\ngamma delta\r\nthe needle again\r\nepsilon\r\nlast needle here\r\n",
        );
        r.act(UiAction::SearchPane);
        type_text(r, "needle");
        r.frame();
    }

    /// A URL under the pointer: underlined, pointer cursor, target tooltip.
    pub fn link_hover(r: &mut Rig) {
        shell_with(
            r,
            b"docs: https://thegn.dev/guide and more text\r\nnext line\r\n",
        );
        let on = cell_px(r, 14, 0);
        pointer(r, on);
        r.frame();
    }

    /// Wide and emoji glyphs, combining marks and every attribute the grid draws.
    pub fn text_styles(r: &mut Rig) {
        shell_with(
            r,
            "wide: \u{1f600}\u{1f600}\u{1f600}  in text: a\u{1f600}b  combining: e\u{301}a\u{308}\r\n\
             \x1b[4mplain\x1b[0m \x1b[4:2mdouble\x1b[0m \x1b[4:3m\x1b[58;2;255;80;80mcurly red\x1b[0m \x1b[4:4mdotted\x1b[0m \x1b[4:5mdashed\x1b[0m\r\n\
             \x1b[9mstrike\x1b[0m \x1b[2mdim\x1b[0m \x1b[1mbold\x1b[0m \x1b[3mitalic\x1b[0m \x1b[7minverse\x1b[0m \x1b[8mhidden\x1b[0m|\r\n\
             \x1b[38;2;255;160;40mtruecolor\x1b[0m \x1b[48;5;24m bg \x1b[0m \u{2500}\u{252c}\u{2500} \u{2588}\u{2593}\u{2592}\u{2591}\r\n"
                .as_bytes(),
        );
    }

    pub fn panel_errors_state(r: &mut Rig) {
        r.attach_demo("logs-55e0", 20);
        panel(r, "thegn/quiet-river", panel_errors());
    }

    pub fn pair_confirm(r: &mut Rig) {
        r.attach_demo("build-7f3a", 10);
        r.update(UiEvent::Net(NetEvent::PairConfirm {
            origin: "http://203.0.113.7:8080".into(),
            warnings: vec![
                "plaintext http: the token and your keystrokes cross the network unencrypted"
                    .into(),
                "unusual port 8080".into(),
            ],
        }));
        assert!(r.app.pair.is_some());
    }

    pub fn disconnected(r: &mut Rig) {
        let p = r.attach_demo("agent-2c91", 40);
        r.update(UiEvent::Net(NetEvent::Conn(ConnState::Reconnecting(
            "link dropped".into(),
        ))));
        r.update(UiEvent::Net(NetEvent::PaneStatus {
            pane: p,
            status: PaneStatus::Reconnecting("link dropped".into()),
        }));
    }
}

// ---- PNG goldens ----------------------------------------------------------------

/// Per-channel tolerance and the number of pixels allowed beyond it, shared by
/// every CPU golden: a libm `pow`/`sin` last-ulp difference on another machine
/// must not fail a test; a missing glyph, a seam or a changed colour must.
pub const TOLERANCE: u8 = 3;
/// See [`TOLERANCE`].
pub const MAX_OFF_PIXELS: usize = 60;

/// Whether `THEGN_GUI_UPDATE_GOLDEN=1` is set.
pub fn updating() -> bool {
    std::env::var_os("THEGN_GUI_UPDATE_GOLDEN").is_some_and(|v| v == "1")
}

/// Compare `frame` with `<dir>/<name>.png`, or record it when updating.
/// Every call also copies the frame to `target/gui-shots/<name>.png` so the
/// images can be looked at without a GPU. On a mismatch the actual image and a
/// diff image (red where the pixel differs beyond the tolerance, the golden
/// dimmed elsewhere) are written beside the golden and their paths printed.
pub fn check_png(dir: &str, name: &str, frame: &CpuFrame) {
    let png = frame.to_png().expect("encode png");
    let shots = repo_target().join("gui-shots");
    // best-effort: the copy is a convenience for humans; a read-only target must not fail the test.
    if std::fs::create_dir_all(&shots).is_ok()
        && let Err(e) = std::fs::write(shots.join(format!("{name}.png")), &png)
    {
        eprintln!("could not copy {name}.png to {}: {e}", shots.display());
    }
    let dir = PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR")
            .unwrap_or_else(|_| env!("CARGO_MANIFEST_DIR").to_string()),
    )
    .join("tests")
    .join(dir);
    let path = dir.join(format!("{name}.png"));
    if updating() {
        std::fs::create_dir_all(&dir).expect("create golden dir");
        std::fs::write(&path, &png).expect("write golden");
        eprintln!("recorded {}", path.display());
        return;
    }
    let artifacts = std::env::var_os("THEGN_GUI_GOLDEN_ARTIFACT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| dir.clone());
    let actual = artifacts.join(format!("{name}.actual.png"));
    let save_actual = || {
        std::fs::create_dir_all(&artifacts)
            .expect("required visual evidence export failed: create mismatch artifact dir");
        std::fs::write(&actual, &png)
            .expect("required visual evidence export failed: write actual");
    };
    let bytes = std::fs::read(&path).unwrap_or_else(|e| {
        save_actual();
        panic!(
            "{}: {e}\n  actual: {}\nrecord it with THEGN_GUI_UPDATE_GOLDEN=1 and look at the image",
            path.display(),
            actual.display()
        )
    });
    let golden = CpuFrame::from_png(&bytes).unwrap_or_else(|e| {
        save_actual();
        panic!("{}: {e}\n  actual: {}", path.display(), actual.display());
    });
    let Some((max, over)) = frame.diff(&golden, TOLERANCE) else {
        save_actual();
        panic!(
            "{name}: rendered {}x{} but the golden is {}x{}\n  actual: {}\n  golden: {}",
            frame.width,
            frame.height,
            golden.width,
            golden.height,
            actual.display(),
            path.display()
        );
    };
    if over > MAX_OFF_PIXELS {
        save_actual();
        let diff = artifacts.join(format!("{name}.diff.png"));
        std::fs::write(
            &diff,
            diff_image(frame, &golden)
                .to_png()
                .expect("required visual evidence export failed: encode diff"),
        )
        .expect("required visual evidence export failed: write diff");
        panic!(
            "{name}: {over} pixels differ by more than {TOLERANCE} (max channel delta {max}; allowed {MAX_OFF_PIXELS})\n  golden: {}\n  actual: {}\n  diff:   {}\n(an intended change: re-record with THEGN_GUI_UPDATE_GOLDEN=1 and look at the image)",
            path.display(),
            actual.display(),
            diff.display()
        );
    }
}

/// Red where `a` and `b` differ beyond the tolerance; `b` at a third of its
/// brightness elsewhere, so the change is visible in context.
pub fn diff_image(a: &CpuFrame, b: &CpuFrame) -> CpuFrame {
    let mut rgba = Vec::with_capacity(b.rgba.len());
    for (pa, pb) in a.rgba.chunks_exact(4).zip(b.rgba.chunks_exact(4)) {
        let d = pa
            .iter()
            .zip(pb)
            .map(|(x, y)| x.abs_diff(*y))
            .max()
            .unwrap_or(0);
        if d > TOLERANCE {
            rgba.extend_from_slice(&[255, 0, 0, 255]);
        } else {
            rgba.extend_from_slice(&[pb[0] / 3, pb[1] / 3, pb[2] / 3, 255]);
        }
    }
    CpuFrame {
        width: b.width,
        height: b.height,
        rgba,
    }
}
