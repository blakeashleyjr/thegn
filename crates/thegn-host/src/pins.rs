//! Pinned programs / daemons — the native host's pin model and supervisor.
//!
//! A *pin* is a configured program (`[[pins]]`) the host manages independently
//! of the tab/worktree it was summoned from: it can render in the top **strip**,
//! as a **float**ing scratch overlay, in the active tab's **layout**, or as its
//! own **tab**. The [`PinSupervisor`] owns the live registrations
//! ([`PinInstance`]s) and the strip's visibility/ratio; it outlives tab and
//! workspace switches, so a daemon pin keeps running while you move around.
//!
//! The supervisor is deliberately *pure*: it never spawns a PTY itself. The event
//! loop (`run.rs`) owns the `Panes` table and asks the supervisor *what* to do
//! (which argv, which env, whether to restart, where the strip panes go); the
//! supervisor records the resulting pane ids. That seam keeps every lifecycle
//! decision unit-testable without a terminal.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thegn_core::config::{Config, Pin, PinCorner, PinLocation, PinRestart};

use crate::compositor::Rect;

/// A persisted running pin: its name + placement. The supervisor re-launches
/// these on resurrect (looking the pin up in config by name).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedPin {
    pub name: String,
    pub placement: String,
}

/// Where a live pin is placed on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinPlacement {
    /// The top strip band (rendered live, side by side).
    Strip,
    /// A floating scratch overlay (one at a time, like the drawer).
    Float,
    /// A tiled pane spliced into the focused tab's center tree.
    Layout,
    /// A small bordered overlay docked in a screen corner (one at a time).
    Corner,
    /// Its own session tab.
    Tab,
}

impl PinPlacement {
    pub fn from_location(loc: PinLocation) -> Self {
        match loc {
            PinLocation::Strip => PinPlacement::Strip,
            PinLocation::Float => PinPlacement::Float,
            PinLocation::Layout => PinPlacement::Layout,
            PinLocation::Corner => PinPlacement::Corner,
            PinLocation::Tab => PinPlacement::Tab,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            PinPlacement::Strip => "strip",
            PinPlacement::Float => "float",
            PinPlacement::Layout => "layout",
            PinPlacement::Corner => "corner",
            PinPlacement::Tab => "tab",
        }
    }
}

/// A pin's liveness, surfaced as the `●/◌/✖` status glyph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinHealth {
    /// Process is up.
    Running,
    /// Not started, or cleanly stopped / unpinned.
    Stopped,
    /// Exited unexpectedly (and not restarted).
    Failed,
}

impl PinHealth {
    /// The status glyph shown in the strip header and tabbar chips. Resolved
    /// through the glyph **token** vocabulary (`caps::glyph`), so it degrades at
    /// the one chokepoint (`● ○ ✖` on capable terminals, `* o x` under ASCII)
    /// with no field read at the call site.
    pub fn glyph(self) -> char {
        use thegn_core::termcaps::Glyph;
        let s = crate::caps::glyph(match self {
            PinHealth::Running => Glyph::DotFilled,
            PinHealth::Stopped => Glyph::DotHollow,
            PinHealth::Failed => Glyph::CrossHeavy,
        });
        s.chars().next().unwrap_or('?')
    }
}

/// What [`PinSupervisor::on_exit`] decided to do with a dead pin pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartDecision {
    /// Respawn the pin (caller spawns a fresh pane and calls `attach`).
    Respawn,
    /// Leave it down; mark `health` per policy (Stopped for clean, Failed else).
    Leave,
}

/// A live pin registration. `pane` is `Some` once materialized.
#[derive(Debug, Clone)]
pub struct PinInstance {
    /// The configured pin name (the dedupe key for singletons).
    pub name: String,
    /// Display label (strip header / chip text).
    pub label: String,
    pub placement: PinPlacement,
    /// The live PTY pane id, when materialized.
    pub pane: Option<u32>,
    pub health: PinHealth,
    pub restart: PinRestart,
    /// Strip apportionment weight (only meaningful for `Strip`).
    pub weight: f32,
}

impl PinInstance {
    fn from_pin(pin: &Pin) -> Self {
        PinInstance {
            name: pin.name.clone(),
            label: pin.display_label().to_string(),
            placement: PinPlacement::from_location(pin.location),
            pane: None,
            health: PinHealth::Stopped,
            restart: pin.restart.clone(),
            weight: pin.strip_weight(),
        }
    }
}

/// A chip rendered in the tabbar: label + status glyph, in `Alt-N` order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinChip {
    pub index: usize,
    pub label: String,
    pub glyph: char,
}

/// Owns the live pin registrations and the strip's runtime state.
#[derive(Debug, Clone)]
pub struct PinSupervisor {
    instances: Vec<PinInstance>,
    strip_visible: bool,
    strip_ratio: f32,
}

impl PinSupervisor {
    pub fn new(strip_visible: bool, strip_ratio: f32) -> Self {
        PinSupervisor {
            instances: Vec::new(),
            strip_visible,
            strip_ratio: strip_ratio.clamp(0.05, 0.9),
        }
    }

    pub fn from_config(cfg: &Config) -> Self {
        Self::new(cfg.strip.visible, cfg.strip.clamped_ratio())
    }

    // --- pure queries -------------------------------------------------------

    pub fn strip_visible(&self) -> bool {
        self.strip_visible
    }

    pub fn strip_ratio(&self) -> f32 {
        self.strip_ratio
    }

    pub fn instances(&self) -> &[PinInstance] {
        &self.instances
    }

    /// True when there is at least one live strip pane (drives strip reservation).
    pub fn has_strip_panes(&self) -> bool {
        self.instances
            .iter()
            .any(|i| i.placement == PinPlacement::Strip && i.pane.is_some())
    }

    /// The instance owning `pane`, if any.
    pub fn instance_of_pane(&self, pane: u32) -> Option<&PinInstance> {
        self.instances.iter().find(|i| i.pane == Some(pane))
    }

    /// Pins visible from `workspace`, scope-filtered (reuses the core helper).
    pub fn resolve<'a>(cfg: &'a Config, workspace: Option<&str>) -> Vec<&'a Pin> {
        cfg.pins_for_workspace(workspace)
    }

    /// The eager pins to launch at startup for `workspace` (config order).
    pub fn eager_pins<'a>(cfg: &'a Config, workspace: Option<&str>) -> Vec<&'a Pin> {
        use thegn_core::config::PinStart;
        Self::resolve(cfg, workspace)
            .into_iter()
            .filter(|p| p.start == PinStart::Eager)
            .collect()
    }

    /// Tabbar chips for the resolved pin set: 1-based `Alt-N` index, label, glyph
    /// (live health if registered, else Stopped). Config order == `Alt-N` order.
    pub fn chips(&self, cfg: &Config, workspace: Option<&str>) -> Vec<PinChip> {
        Self::resolve(cfg, workspace)
            .into_iter()
            .enumerate()
            .map(|(i, p)| {
                // A live instance wins. Otherwise the newest registration
                // still says how the pin last went down: `Failed` must reach
                // the chip, or a crashed pin reads exactly like one never
                // started. A down instance still marked `Running` is a
                // respawn that never landed — the program is dead and was
                // not restarted, which is what `Failed` means.
                let health = self
                    .live_instance(&p.name)
                    .map(|inst| inst.health)
                    .or_else(|| {
                        self.instances
                            .iter()
                            .rev()
                            .find(|inst| inst.name == p.name)
                            .map(|inst| match inst.health {
                                PinHealth::Running => PinHealth::Failed,
                                health => health,
                            })
                    })
                    .unwrap_or(PinHealth::Stopped);
                PinChip {
                    index: i + 1,
                    label: p.display_label().to_string(),
                    glyph: health.glyph(),
                }
            })
            .collect()
    }

    // --- adapter: launch spec ----------------------------------------------

    /// The argv to launch a pin: explicit `args` run directly, else `command`
    /// through the login shell (`exec`'d so signals reach the program).
    pub fn argv(pin: &Pin) -> Vec<String> {
        if !pin.args.is_empty() {
            let mut v = Vec::with_capacity(pin.args.len() + 1);
            v.push(pin.command.clone());
            v.extend(pin.args.iter().cloned());
            v
        } else {
            thegn_core::shellinv::exec_argv(&thegn_core::util::shell(), pin.command.trim())
        }
    }

    /// The per-program env to inject (a clone of the pin's `env` map).
    pub fn spawn_env(pin: &Pin) -> BTreeMap<String, String> {
        pin.env.clone()
    }

    // --- lifecycle ----------------------------------------------------------

    /// Find a live (materialized) instance by name — the singleton dedupe seam.
    pub fn live_instance(&self, name: &str) -> Option<&PinInstance> {
        self.instances
            .iter()
            .find(|i| i.name == name && i.pane.is_some())
    }

    /// Register a freshly-spawned pin pane. Returns the slot index.
    pub fn attach(&mut self, pin: &Pin, pane: u32) -> usize {
        // A fresh launch supersedes any down registration of the same pin, so
        // stale `Failed` records neither pile up nor resurface in the chip once
        // this launch is unpinned.
        self.instances
            .retain(|i| !(i.name == pin.name && i.pane.is_none()));
        let mut inst = PinInstance::from_pin(pin);
        inst.pane = Some(pane);
        inst.health = PinHealth::Running;
        self.instances.push(inst);
        self.instances.len() - 1
    }

    /// Decide what to do when a pin pane exits. `clean` = exited with status 0.
    /// Marks `health` and returns whether the caller should respawn.
    pub fn on_exit(&mut self, pane: u32, clean: bool) -> RestartDecision {
        let Some(index) = self.instances.iter().position(|i| i.pane == Some(pane)) else {
            return RestartDecision::Leave;
        };
        let decision = {
            let inst = &mut self.instances[index];
            inst.pane = None;
            let restart = matches!(
                (&inst.restart, clean),
                (PinRestart::Always, _) | (PinRestart::OnFailure, false)
            );
            if restart {
                inst.health = PinHealth::Running; // about to respawn
                RestartDecision::Respawn
            } else {
                inst.health = if clean {
                    PinHealth::Stopped
                } else {
                    PinHealth::Failed
                };
                RestartDecision::Leave
            }
        };
        // Registration order is useful for live panes, but chips need the most
        // recent down outcome when a non-singleton pin has several instances.
        if index + 1 < self.instances.len() {
            let exited = self.instances.remove(index);
            self.instances.push(exited);
        }
        decision
    }

    /// Rebind an instance to a respawned pane (after `on_exit` → `Respawn`).
    /// Matches the most-recent down instance of `name`.
    pub fn reattach(&mut self, name: &str, pane: u32) {
        if let Some(inst) = self
            .instances
            .iter_mut()
            .rev()
            .find(|i| i.name == name && i.pane.is_none())
        {
            inst.pane = Some(pane);
            inst.health = PinHealth::Running;
        }
    }

    /// Promote an existing pane (e.g. a focused center pane) into a pin slot.
    pub fn promote(&mut self, name: &str, label: &str, placement: PinPlacement, pane: u32) {
        self.instances.push(PinInstance {
            name: name.to_string(),
            label: label.to_string(),
            placement,
            pane: Some(pane),
            health: PinHealth::Running,
            restart: PinRestart::Never,
            weight: 1.0,
        });
    }

    /// Unpin (remove) the live instance with `name`. Returns the pane id the
    /// caller must reap, if it was materialized.
    pub fn unpin(&mut self, name: &str) -> Option<u32> {
        let idx = self
            .instances
            .iter()
            .position(|i| i.name == name && i.pane.is_some())?;
        let inst = self.instances.remove(idx);
        inst.pane
    }

    // --- persistence --------------------------------------------------------

    /// Snapshot the live (materialized) pins for resurrect, in registration order.
    pub fn persisted(&self) -> Vec<PersistedPin> {
        self.instances
            .iter()
            .filter(|i| i.pane.is_some())
            .map(|i| PersistedPin {
                name: i.name.clone(),
                placement: i.placement.as_str().to_string(),
            })
            .collect()
    }

    /// Serialize the live pin set to JSON for `session_state.pin_state`.
    pub fn to_json(&self) -> String {
        serde_json::to_string(&self.persisted()).unwrap_or_else(|_| "[]".into())
    }

    /// Parse a persisted pin set; bad JSON degrades to empty (never blocks
    /// resurrect). Only pins still present in `cfg` (by name) AND visible from
    /// `workspace` are returned, so a removed `[[pins]]` entry doesn't
    /// resurrect, and neither does a workspace-scoped pin recorded under
    /// another workspace's session (the supervisor outlives warm workspace
    /// switches, so a switch can persist another workspace's live pins here).
    pub fn parse_persisted(json: &str, cfg: &Config, workspace: Option<&str>) -> Vec<PersistedPin> {
        let visible = Self::resolve(cfg, workspace);
        serde_json::from_str::<Vec<PersistedPin>>(json)
            .unwrap_or_default()
            .into_iter()
            .filter(|p| visible.iter().any(|pin| pin.name == p.name))
            .collect()
    }

    // --- strip geometry -----------------------------------------------------

    pub fn toggle_strip(&mut self) {
        self.strip_visible = !self.strip_visible;
    }

    /// Nudge the strip ratio by `delta`, clamped to the sane band.
    pub fn adjust_ratio(&mut self, delta: f32) {
        self.strip_ratio = (self.strip_ratio + delta).clamp(0.05, 0.9);
    }

    /// Lay out the live strip panes left-to-right within `rect`, apportioned by
    /// weight. A 1-row header per pin is the caller's concern; this hands back the
    /// full per-pin rect. Mirrors `center.rs`'s remainder-absorbing apportionment.
    pub fn strip_layout(&self, rect: Rect) -> Vec<(u32, Rect)> {
        let live: Vec<&PinInstance> = self
            .instances
            .iter()
            .filter(|i| i.placement == PinPlacement::Strip && i.pane.is_some())
            .collect();
        if live.is_empty() || rect.cols == 0 || rect.rows == 0 {
            return Vec::new();
        }
        // A non-finite or non-positive weight falls back to the default 1.0.
        let weight = |i: &PinInstance| {
            if i.weight.is_finite() && i.weight > 0.0 {
                f64::from(i.weight)
            } else {
                1.0
            }
        };
        let total: f64 = live.iter().map(|i| weight(i)).sum();
        // Each pane ends at the rounded *cumulative* boundary, so the widths
        // always sum to exactly `rect.cols` and no pane starts past the rect,
        // however many pins share a narrow strip.
        let mut out = Vec::with_capacity(live.len());
        let mut offset = 0usize;
        let mut acc = 0.0f64;
        for (i, inst) in live.iter().enumerate() {
            acc += weight(inst);
            let end = if i + 1 == live.len() {
                rect.cols
            } else {
                (((acc / total) * rect.cols as f64).round() as usize).clamp(offset, rect.cols)
            };
            let cols = end - offset;
            out.push((
                inst.pane.unwrap(),
                Rect {
                    x: rect.x + offset,
                    y: rect.y,
                    cols,
                    rows: rect.rows,
                },
            ));
            offset += cols;
        }
        out
    }
}

/// The outer rect a corner pin occupies: `width`×`height` (already resolved to
/// cells) clamped to `[1, screen]` and anchored to `corner` inside the full
/// `cols`×`rows` screen. Pure — unit-tested. The bordered card is drawn over
/// this rect; the PTY/emulator gets [`inset1`] of it.
pub fn corner_rect(
    corner: PinCorner,
    width: usize,
    height: usize,
    cols: usize,
    rows: usize,
) -> Rect {
    let w = width.clamp(1, cols.max(1));
    let h = height.clamp(1, rows.max(1));
    let (right, bottom) = match corner {
        PinCorner::TopLeft => (false, false),
        PinCorner::TopRight => (true, false),
        PinCorner::BottomLeft => (false, true),
        PinCorner::BottomRight => (true, true),
    };
    Rect {
        x: if right { cols.saturating_sub(w) } else { 0 },
        y: if bottom { rows.saturating_sub(h) } else { 0 },
        cols: w,
        rows: h,
    }
}

/// Inset a rect by a single cell on every side (the card's border ring). The
/// content rect handed to the PTY. Degenerate rects collapse toward zero.
pub fn inset1(r: Rect) -> Rect {
    Rect {
        x: r.x + 1,
        y: r.y + 1,
        cols: r.cols.saturating_sub(2),
        rows: r.rows.saturating_sub(2),
    }
}

/// Working directory for a pin: explicit `cwd`, else the active tab's worktree,
/// else `$HOME` / cwd.
pub(crate) fn pin_cwd(
    pin: &thegn_core::config::Pin,
    active_dir: Option<std::path::PathBuf>,
) -> std::path::PathBuf {
    if let Some(c) = &pin.cwd {
        let expanded = thegn_core::util::expand_tilde(c);
        return std::path::PathBuf::from(expanded);
    }
    active_dir
        .or_else(|| std::env::current_dir().ok())
        .or_else(|| std::env::var("HOME").ok().map(std::path::PathBuf::from))
        .unwrap_or_else(|| std::path::PathBuf::from("/"))
}

/// Spawn a pin's program into a pane and register it with the supervisor.
/// Sized to the strip body for strip pins, else the center. Returns the pane id.
pub(crate) fn spawn_pin(
    pin: &thegn_core::config::Pin,
    panes: &mut crate::panes::Panes,
    supervisor: &mut PinSupervisor,
    active_dir: Option<std::path::PathBuf>,
    center: Rect,
) -> anyhow::Result<u32> {
    let argv = PinSupervisor::argv(pin);
    let env: Vec<(String, String)> = PinSupervisor::spawn_env(pin).into_iter().collect();
    let cwd = pin_cwd(pin, active_dir);
    // Pins are ephemeral chrome — never daemon-routed (see spawn_argv_env_local).
    match panes.spawn_argv_env_local(&argv, Some(&cwd), &env, center) {
        Ok(id) => {
            supervisor.attach(pin, id);
            Ok(id)
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_core::config::{PinScope, PinStart};

    fn pin(name: &str, loc: PinLocation) -> Pin {
        Pin {
            name: name.into(),
            command: name.into(),
            args: Vec::new(),
            cwd: None,
            location: loc,
            scope: PinScope::Global,
            workspace: None,
            start: PinStart::Lazy,
            restart: PinRestart::Never,
            singleton: true,
            env: Default::default(),
            label: None,
            ratio: None,
            corner: thegn_core::config::PinCorner::BottomRight,
            corner_width: None,
            corner_height: None,
        }
    }

    #[test]
    fn corner_rect_anchors_each_corner() {
        // 100x40 screen, a 30x12 card.
        assert_eq!(
            corner_rect(PinCorner::TopLeft, 30, 12, 100, 40),
            Rect {
                x: 0,
                y: 0,
                cols: 30,
                rows: 12
            }
        );
        assert_eq!(
            corner_rect(PinCorner::TopRight, 30, 12, 100, 40),
            Rect {
                x: 70,
                y: 0,
                cols: 30,
                rows: 12
            }
        );
        assert_eq!(
            corner_rect(PinCorner::BottomLeft, 30, 12, 100, 40),
            Rect {
                x: 0,
                y: 28,
                cols: 30,
                rows: 12
            }
        );
        assert_eq!(
            corner_rect(PinCorner::BottomRight, 30, 12, 100, 40),
            Rect {
                x: 70,
                y: 28,
                cols: 30,
                rows: 12
            }
        );
    }

    #[test]
    fn corner_rect_clamps_oversize_to_screen() {
        // A card larger than the screen clamps to the full screen at the origin.
        let r = corner_rect(PinCorner::BottomRight, 200, 200, 100, 40);
        assert_eq!(
            r,
            Rect {
                x: 0,
                y: 0,
                cols: 100,
                rows: 40
            }
        );
        // Width/height never collapse below 1 even on a degenerate screen.
        let r = corner_rect(PinCorner::TopLeft, 0, 0, 0, 0);
        assert_eq!(
            r,
            Rect {
                x: 0,
                y: 0,
                cols: 1,
                rows: 1
            }
        );
    }

    #[test]
    fn inset1_carves_the_border_ring() {
        assert_eq!(
            inset1(Rect {
                x: 70,
                y: 28,
                cols: 30,
                rows: 12
            }),
            Rect {
                x: 71,
                y: 29,
                cols: 28,
                rows: 10
            }
        );
        // A 1-cell rect collapses to zero content, not underflow.
        assert_eq!(
            inset1(Rect {
                x: 5,
                y: 5,
                cols: 1,
                rows: 1
            }),
            Rect {
                x: 6,
                y: 6,
                cols: 0,
                rows: 0
            }
        );
    }

    #[test]
    fn glyphs_reflect_health() {
        assert_eq!(PinHealth::Running.glyph(), '\u{25cf}');
        assert_eq!(PinHealth::Stopped.glyph(), '\u{25cb}');
        assert_eq!(PinHealth::Failed.glyph(), '\u{2716}');
    }

    #[test]
    fn argv_uses_explicit_args_directly_else_shell() {
        let mut p = pin("logs", PinLocation::Strip);
        assert_eq!(PinSupervisor::argv(&p)[0], thegn_core::util::shell());
        assert!(
            PinSupervisor::argv(&p)
                .last()
                .unwrap()
                .contains("exec logs")
        );

        p.command = "btop".into();
        p.args = vec!["--utf-force".into()];
        assert_eq!(PinSupervisor::argv(&p), vec!["btop", "--utf-force"]);
    }

    #[test]
    fn scope_filters_resolve_to_workspace() {
        let mut global = pin("mail", PinLocation::Float);
        global.scope = PinScope::Global;
        let mut local = pin("devlog", PinLocation::Strip);
        local.scope = PinScope::Workspace;
        local.workspace = Some("repoA".into());
        let cfg = Config {
            pins: vec![global, local],
            ..Config::default()
        };

        let in_a: Vec<_> = PinSupervisor::resolve(&cfg, Some("repoA"))
            .iter()
            .map(|p| p.name.clone())
            .collect();
        assert_eq!(in_a, vec!["mail", "devlog"]);

        let in_b: Vec<_> = PinSupervisor::resolve(&cfg, Some("repoB"))
            .iter()
            .map(|p| p.name.clone())
            .collect();
        assert_eq!(in_b, vec!["mail"]); // global only
    }

    #[test]
    fn eager_pins_are_the_eager_ones() {
        let mut a = pin("a", PinLocation::Strip);
        a.start = PinStart::Eager;
        let b = pin("b", PinLocation::Strip); // lazy
        let cfg = Config {
            pins: vec![a, b],
            ..Config::default()
        };
        let names: Vec<_> = PinSupervisor::eager_pins(&cfg, None)
            .iter()
            .map(|p| p.name.clone())
            .collect();
        assert_eq!(names, vec!["a"]);
    }

    #[test]
    fn singleton_dedupe_via_live_instance() {
        let mut sup = PinSupervisor::new(true, 0.2);
        let p = pin("mail", PinLocation::Float);
        assert!(sup.live_instance("mail").is_none());
        sup.attach(&p, 7);
        assert_eq!(sup.live_instance("mail").map(|i| i.pane), Some(Some(7)));
    }

    #[test]
    fn on_exit_respects_restart_policy() {
        let mut sup = PinSupervisor::new(true, 0.2);

        let mut always = pin("a", PinLocation::Strip);
        always.restart = PinRestart::Always;
        sup.attach(&always, 1);
        assert_eq!(sup.on_exit(1, true), RestartDecision::Respawn);

        let mut onfail = pin("f", PinLocation::Strip);
        onfail.restart = PinRestart::OnFailure;
        sup.attach(&onfail, 2);
        assert_eq!(sup.on_exit(2, true), RestartDecision::Leave); // clean → no
        sup.reattach("f", 3);
        assert_eq!(sup.on_exit(3, false), RestartDecision::Respawn); // crash → yes

        let never = pin("n", PinLocation::Strip);
        sup.attach(&never, 4);
        assert_eq!(sup.on_exit(4, false), RestartDecision::Leave);
        assert_eq!(
            sup.instances()
                .iter()
                .find(|i| i.name == "n")
                .unwrap()
                .health,
            PinHealth::Failed
        );
    }

    #[test]
    fn unpin_removes_and_returns_pane() {
        let mut sup = PinSupervisor::new(true, 0.2);
        sup.attach(&pin("mail", PinLocation::Float), 9);
        assert_eq!(sup.unpin("mail"), Some(9));
        assert!(sup.live_instance("mail").is_none());
        assert_eq!(sup.unpin("mail"), None);
    }

    #[test]
    fn strip_layout_apportions_by_weight_without_gaps() {
        let mut sup = PinSupervisor::new(true, 0.2);
        let mut a = pin("a", PinLocation::Strip);
        a.ratio = Some(2.0);
        let b = pin("b", PinLocation::Strip); // weight 1.0
        let ia = sup.attach(&a, 1);
        let ib = sup.attach(&b, 2);
        assert_eq!((ia, ib), (0, 1));

        let rect = Rect {
            x: 0,
            y: 1,
            cols: 90,
            rows: 8,
        };
        let l = sup.strip_layout(rect);
        assert_eq!(l.len(), 2);
        // 2:1 of 90 → 60 + 30, no gaps.
        assert_eq!(l[0].1.cols + l[1].1.cols, 90);
        assert!(l[0].1.cols > l[1].1.cols);
        assert_eq!(l[1].1.x, l[0].1.cols);
        assert_eq!(l[0].1.y, 1);
    }

    #[test]
    fn strip_layout_never_overflows_a_narrow_strip() {
        // Four equal pins in a 2-column strip: per-pane rounding gave 1+1+1+0,
        // three columns wide, with the third pane starting outside the rect.
        let mut sup = PinSupervisor::new(true, 0.2);
        for (n, name) in ["a", "b", "c", "d"].into_iter().enumerate() {
            sup.attach(&pin(name, PinLocation::Strip), n as u32 + 1);
        }
        let rect = Rect {
            x: 10,
            y: 0,
            cols: 2,
            rows: 4,
        };
        let l = sup.strip_layout(rect);
        assert_eq!(l.len(), 4);
        assert_eq!(l.iter().map(|(_, r)| r.cols).sum::<usize>(), 2);
        for (_, r) in &l {
            assert!(
                r.x + r.cols <= rect.x + rect.cols,
                "{r:?} overflows {rect:?}"
            );
        }
        // Contiguous, left to right.
        let mut x = rect.x;
        for (_, r) in &l {
            assert_eq!(r.x, x);
            x += r.cols;
        }
    }

    #[test]
    fn strip_layout_treats_an_infinite_weight_as_default() {
        let mut sup = PinSupervisor::new(true, 0.2);
        let mut a = pin("a", PinLocation::Strip);
        a.ratio = Some(f32::INFINITY);
        sup.attach(&a, 1);
        sup.attach(&pin("b", PinLocation::Strip), 2);
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 80,
            rows: 4,
        };
        let l = sup.strip_layout(rect);
        assert_eq!((l[0].1.cols, l[1].1.cols), (40, 40));
    }

    #[test]
    fn strip_layout_preserves_proportions_when_f32_weights_would_overflow() {
        let mut sup = PinSupervisor::new(true, 0.2);
        let mut a = pin("a", PinLocation::Strip);
        a.ratio = Some(3.0e38);
        let mut b = pin("b", PinLocation::Strip);
        b.ratio = Some(1.0e38);
        sup.attach(&a, 1);
        sup.attach(&b, 2);
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 80,
            rows: 4,
        };
        let layout = sup.strip_layout(rect);
        assert_eq!((layout[0].1.cols, layout[1].1.cols), (60, 20));
    }

    #[test]
    fn strip_layout_skips_unmaterialized_and_non_strip() {
        let mut sup = PinSupervisor::new(true, 0.2);
        sup.attach(&pin("float", PinLocation::Float), 1); // wrong placement
        let strip = pin("s", PinLocation::Strip);
        let idx = sup.attach(&strip, 2);
        sup.instances[idx].pane = None; // not materialized
        let rect = Rect {
            x: 0,
            y: 0,
            cols: 80,
            rows: 6,
        };
        assert!(sup.strip_layout(rect).is_empty());
        assert!(!sup.has_strip_panes());
    }

    #[test]
    fn toggle_and_ratio_adjust_clamp() {
        let mut sup = PinSupervisor::new(true, 0.2);
        sup.toggle_strip();
        assert!(!sup.strip_visible());
        sup.adjust_ratio(5.0);
        assert_eq!(sup.strip_ratio(), 0.9);
        sup.adjust_ratio(-5.0);
        assert_eq!(sup.strip_ratio(), 0.05);
    }

    #[test]
    fn persisted_round_trips_through_json_filtered_by_config() {
        let mut cfg = Config {
            pins: vec![
                pin("mail", PinLocation::Float),
                pin("logs", PinLocation::Strip),
            ],
            ..Config::default()
        };
        let mut sup = PinSupervisor::new(true, 0.2);
        sup.attach(&cfg.pins[0], 1);
        sup.attach(&cfg.pins[1], 2);
        let json = sup.to_json();
        let back = PinSupervisor::parse_persisted(&json, &cfg, None);
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].name, "mail");
        assert_eq!(back[0].placement, "float");
        assert_eq!(back[1].placement, "strip");

        // A pin no longer in config is dropped on resurrect.
        cfg.pins.remove(0);
        let back2 = PinSupervisor::parse_persisted(&json, &cfg, None);
        assert_eq!(back2.len(), 1);
        assert_eq!(back2[0].name, "logs");

        // Bad JSON degrades to empty.
        assert!(PinSupervisor::parse_persisted("not json", &cfg, None).is_empty());
    }

    #[test]
    fn persisted_workspace_pin_does_not_resurrect_in_another_workspace() {
        // A warm switch keeps the supervisor (and repoA's live workspace pin)
        // while `session.id` becomes repoB, so repoB's persisted state can name
        // a pin scoped to repoA. Resurrecting it in repoB would run repoA's
        // program, with its env, in repoB's worktree.
        let mut scoped = pin("prod-console", PinLocation::Strip);
        scoped.scope = PinScope::Workspace;
        scoped.workspace = Some("repoA".into());
        let cfg = Config {
            pins: vec![pin("mail", PinLocation::Float), scoped],
            ..Config::default()
        };
        let mut sup = PinSupervisor::new(true, 0.2);
        sup.attach(&cfg.pins[0], 1);
        sup.attach(&cfg.pins[1], 2);
        let json = sup.to_json();

        let names = |ws: Option<&str>| -> Vec<String> {
            PinSupervisor::parse_persisted(&json, &cfg, ws)
                .into_iter()
                .map(|p| p.name)
                .collect()
        };
        assert_eq!(names(Some("repoB")), vec!["mail"]);
        assert_eq!(names(None), vec!["mail"]);
        assert_eq!(names(Some("repoA")), vec!["mail", "prod-console"]);
    }

    #[test]
    fn persisted_only_includes_materialized_pins() {
        let mut sup = PinSupervisor::new(true, 0.2);
        let idx = sup.attach(&pin("down", PinLocation::Strip), 5);
        sup.instances[idx].pane = None; // not live
        sup.attach(&pin("up", PinLocation::Strip), 6);
        let names: Vec<_> = sup.persisted().into_iter().map(|p| p.name).collect();
        assert_eq!(names, vec!["up"]);
    }

    #[test]
    fn chips_track_health_in_alt_n_order() {
        let cfg = Config {
            pins: vec![pin("a", PinLocation::Strip), pin("b", PinLocation::Float)],
            ..Config::default()
        };
        let mut sup = PinSupervisor::new(true, 0.2);
        sup.attach(&cfg.pins[0], 1); // a is running
        let chips = sup.chips(&cfg, None);
        assert_eq!(chips.len(), 2);
        assert_eq!(chips[0].index, 1);
        assert_eq!(chips[0].label, "a");
        assert_eq!(chips[0].glyph, PinHealth::Running.glyph());
        assert_eq!(chips[1].glyph, PinHealth::Stopped.glyph());
    }

    #[test]
    fn chips_show_a_crashed_pin_as_failed() {
        let cfg = Config {
            pins: vec![pin("a", PinLocation::Strip), pin("b", PinLocation::Strip)],
            ..Config::default()
        };
        let mut sup = PinSupervisor::new(true, 0.2);
        sup.attach(&cfg.pins[0], 1);
        sup.attach(&cfg.pins[1], 2);
        // `a` crashes (restart = never); `b` stops cleanly.
        assert_eq!(sup.on_exit(1, false), RestartDecision::Leave);
        assert_eq!(sup.on_exit(2, true), RestartDecision::Leave);
        let chips = sup.chips(&cfg, None);
        assert_eq!(chips[0].glyph, PinHealth::Failed.glyph());
        assert_eq!(chips[1].glyph, PinHealth::Stopped.glyph());
    }

    #[test]
    fn chips_show_latest_down_outcome_by_exit_order_for_non_singletons() {
        let mut multi = pin("a", PinLocation::Strip);
        multi.singleton = false;
        let cfg = Config {
            pins: vec![multi.clone()],
            ..Config::default()
        };
        let mut sup = PinSupervisor::new(true, 0.2);
        sup.attach(&multi, 1);
        sup.attach(&multi, 2);
        assert_eq!(sup.on_exit(2, true), RestartDecision::Leave);
        assert_eq!(sup.chips(&cfg, None)[0].glyph, PinHealth::Running.glyph());
        assert_eq!(sup.on_exit(1, false), RestartDecision::Leave);
        assert_eq!(sup.chips(&cfg, None)[0].glyph, PinHealth::Failed.glyph());
    }

    #[test]
    fn chips_show_a_respawn_that_never_landed_as_failed() {
        let mut always = pin("a", PinLocation::Strip);
        always.restart = PinRestart::Always;
        let cfg = Config {
            pins: vec![always],
            ..Config::default()
        };
        let mut sup = PinSupervisor::new(true, 0.2);
        sup.attach(&cfg.pins[0], 1);
        assert_eq!(sup.on_exit(1, false), RestartDecision::Respawn);
        // The caller's spawn failed, so no `reattach` followed.
        assert_eq!(sup.chips(&cfg, None)[0].glyph, PinHealth::Failed.glyph());
    }

    #[test]
    fn spawn_pin_preserves_the_spawn_error_and_does_not_register_a_pane() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("missing-pin-executable");
        let mut pin = pin("missing-executable", PinLocation::Strip);
        pin.command = missing.to_string_lossy().into_owned();
        pin.args = vec!["positional-secret".into()];
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let mut panes = crate::panes::Panes::new(tx);
        let mut supervisor = PinSupervisor::new(true, 0.2);

        let error = spawn_pin(
            &pin,
            &mut panes,
            &mut supervisor,
            None,
            Rect {
                x: 0,
                y: 0,
                cols: 80,
                rows: 24,
            },
        )
        .expect_err("a missing executable must fail to spawn");

        let rendered = format!("{error:#}");
        #[cfg(windows)]
        assert!(
            rendered.contains("The system cannot find the file specified"),
            "the CreateProcessW failure cause must be retained: {rendered}"
        );
        #[cfg(unix)]
        assert!(
            rendered.contains("No such file or directory") || rendered.contains("os error 2"),
            "the executable lookup failure must be retained: {rendered}"
        );
        assert_eq!(
            panes.table.len(),
            0,
            "failed spawn must not register a pane"
        );
        assert!(supervisor.instances().is_empty());
    }

    #[test]
    fn relaunch_supersedes_a_stale_failure() {
        let cfg = Config {
            pins: vec![pin("a", PinLocation::Strip)],
            ..Config::default()
        };
        let mut sup = PinSupervisor::new(true, 0.2);
        sup.attach(&cfg.pins[0], 1);
        sup.on_exit(1, false); // Failed
        sup.attach(&cfg.pins[0], 2); // summoned again
        assert_eq!(sup.instances().len(), 1, "the down record is replaced");
        assert_eq!(sup.unpin("a"), Some(2));
        // Unpinning the fresh launch must not resurrect the old crash glyph.
        assert_eq!(sup.chips(&cfg, None)[0].glyph, PinHealth::Stopped.glyph());
    }
}
