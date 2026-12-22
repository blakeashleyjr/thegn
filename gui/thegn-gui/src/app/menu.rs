//! The sidebar's context menu: a short list of actions for one row, opened by
//! a right-click or the menu key, run by Enter or a click.
//!
//! Like the dialogs, the model is pure (keys in, a [`MenuStep`] out) and so is
//! its geometry. An entry the daemon cannot do is **shown disabled with the
//! reason** rather than left out: the menu stays the same shape on every
//! daemon, and the user learns what a newer one would add.

use thegn_gfx::Rect;
use thegn_term::input::Key;

use crate::actions::UiAction;

/// What running an entry does.
#[derive(Clone, Debug, PartialEq)]
pub enum MenuAction {
    /// Run an action on the row the menu was opened for (which is selected).
    Ui(UiAction),
    /// Copy this text.
    Copy(String),
}

/// One entry.
#[derive(Clone, Debug, PartialEq)]
pub struct MenuItem {
    /// What it says.
    pub label: String,
    /// What it does.
    pub action: MenuAction,
    /// A key hint on the right.
    pub hint: Option<String>,
    /// Whether it can run.
    pub enabled: bool,
    /// Why it cannot, shown on the right instead of the hint.
    pub reason: Option<String>,
    /// A destructive entry (drawn in the error colour).
    pub danger: bool,
    /// A separator above it.
    pub gap_before: bool,
}

impl MenuItem {
    /// A plain entry running `action`.
    pub fn ui(label: impl Into<String>, action: UiAction) -> Self {
        Self {
            label: label.into(),
            action: MenuAction::Ui(action),
            hint: None,
            enabled: true,
            reason: None,
            danger: false,
            gap_before: false,
        }
    }

    /// The same, with a key hint.
    pub fn hint(mut self, hint: Option<String>) -> Self {
        self.hint = hint;
        self
    }

    /// The same, disabled for `reason`.
    pub fn unless(mut self, available: bool, reason: &str) -> Self {
        if !available {
            self.enabled = false;
            self.reason = Some(reason.to_string());
        }
        self
    }

    /// The same, destructive.
    pub fn danger(mut self) -> Self {
        self.danger = true;
        self
    }

    /// The same, with a separator above it.
    pub fn gap(mut self) -> Self {
        self.gap_before = true;
        self
    }
}

/// What a key did to the menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MenuStep {
    /// Nothing.
    Idle,
    /// The highlight moved.
    Changed,
    /// Run entry `n`.
    Run(usize),
    /// Closed.
    Close,
}

/// An open menu.
#[derive(Clone, Debug, PartialEq)]
pub struct Menu {
    /// Where it opened (physical px): its top-left, or the corner it flips from.
    pub anchor: (f32, f32),
    /// The entries.
    pub items: Vec<MenuItem>,
    /// The highlighted entry.
    pub selected: Option<usize>,
}

impl Menu {
    /// A menu at `anchor` with the first enabled entry highlighted.
    pub fn new(anchor: (f32, f32), items: Vec<MenuItem>) -> Self {
        let selected = items.iter().position(|i| i.enabled);
        Self {
            anchor,
            items,
            selected,
        }
    }

    fn step(&mut self, delta: isize) {
        let n = self.items.len() as isize;
        if n == 0 || !self.items.iter().any(|i| i.enabled) {
            return;
        }
        let start: isize = if delta > 0 { -1 } else { n };
        let mut at = self.selected.map_or(start, |s| s as isize);
        loop {
            at = (at + delta).rem_euclid(n);
            if self.items[at as usize].enabled {
                self.selected = Some(at as usize);
                return;
            }
        }
    }

    /// Highlight entry `i` (a pointer over it); false when it is not one.
    pub fn hover(&mut self, i: usize) -> bool {
        if self.items.get(i).is_some_and(|it| it.enabled) && self.selected != Some(i) {
            self.selected = Some(i);
            return true;
        }
        false
    }

    /// A key press: the arrows and Tab walk the enabled entries, Home / End
    /// jump, Enter and Space run, Escape and Left close.
    pub fn on_key(&mut self, key: Option<Key>) -> MenuStep {
        match key {
            Some(Key::Down | Key::Tab) => {
                self.step(1);
                MenuStep::Changed
            }
            Some(Key::Up) => {
                self.step(-1);
                MenuStep::Changed
            }
            Some(Key::Home) => {
                self.selected = self.items.iter().position(|i| i.enabled);
                MenuStep::Changed
            }
            Some(Key::End) => {
                self.selected = self.items.iter().rposition(|i| i.enabled);
                MenuStep::Changed
            }
            Some(Key::Enter | Key::Char(' ')) => match self.selected {
                Some(i) if self.items.get(i).is_some_and(|it| it.enabled) => MenuStep::Run(i),
                _ => MenuStep::Idle,
            },
            Some(Key::Escape | Key::Left) => MenuStep::Close,
            _ => MenuStep::Idle,
        }
    }

    /// This menu's layout in `window` at `scale`.
    pub fn geom(&self, window: Rect, scale: f32) -> MenuGeom {
        geom(self, window, scale)
    }
}

const W: f32 = 264.0;
const ROW_H: f32 = 28.0;
/// The shortest an entry gets squeezed to in a short window: the body line.
const MIN_ROW_H: f32 = 18.0;
const PAD: f32 = 6.0;
const SEP: f32 = 7.0;
/// The least space left between the menu and the window's edge (logical px).
const EDGE: f32 = 4.0;

/// Where the entries go (physical px).
#[derive(Clone, Debug, PartialEq)]
pub struct MenuGeom {
    /// The whole menu.
    pub panel: Rect,
    /// One rect per entry.
    pub rows: Vec<Rect>,
}

impl MenuGeom {
    /// The entry under `(x, y)`.
    pub fn item_at(&self, x: f32, y: f32) -> Option<usize> {
        self.rows
            .iter()
            .position(|r| x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h)
    }
}

fn geom(m: &Menu, window: Rect, s: f32) -> MenuGeom {
    let edge = (EDGE * s).round();
    let w = (W * s).min((window.w - 2.0 * edge).max(0.0)).round();
    let pad = (PAD * s).round();
    let seps = m.items.iter().filter(|i| i.gap_before).count() as f32;
    let sep = (SEP * s).round();
    // A window too short for every entry at the usual height squeezes the
    // rows (down to MIN_ROW_H, where the type still fits) so the whole menu
    // stays inside it.
    let n = m.items.len().max(1) as f32;
    let room = ((window.h - 2.0 * edge) - 2.0 * pad - seps * sep).max(0.0);
    let row = (ROW_H * s)
        .round()
        .min((room / n).floor().max((MIN_ROW_H * s).round()));
    let h =
        (2.0 * pad + m.items.len() as f32 * row + seps * sep).min((window.h - 2.0 * edge).max(0.0));
    // Open down-right of the anchor; flip to the other side of it when that
    // would leave the window, then clamp so the menu never does.
    let (ax, ay) = m.anchor;
    let x = if ax + w + edge > window.x + window.w {
        ax - w
    } else {
        ax
    };
    let y = if ay + h + edge > window.y + window.h {
        ay - h
    } else {
        ay
    };
    let x = x
        .clamp(
            window.x + edge,
            (window.x + window.w - w - edge).max(window.x + edge),
        )
        .round();
    let y = y
        .clamp(
            window.y + edge,
            (window.y + window.h - h - edge).max(window.y + edge),
        )
        .round();
    let mut cy = y + pad;
    let mut rows = Vec::with_capacity(m.items.len());
    for it in &m.items {
        if it.gap_before {
            cy += sep;
        }
        rows.push(Rect::new(
            x + (PAD * s / 2.0).round(),
            cy,
            w - 2.0 * (PAD * s / 2.0).round(),
            row,
        ));
        cy += row;
    }
    MenuGeom {
        panel: Rect::new(x, y, w, h),
        rows,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items() -> Vec<MenuItem> {
        vec![
            MenuItem::ui("Open", UiAction::NewSession),
            MenuItem::ui("Rename…", UiAction::NewSession).unless(false, "needs worktrees.rename"),
            MenuItem::ui("Pin", UiAction::NewSession),
            MenuItem::ui("Close…", UiAction::NewSession).danger().gap(),
        ]
    }

    #[test]
    fn the_first_enabled_entry_is_highlighted_and_disabled_ones_are_skipped() {
        let mut m = Menu::new((10.0, 10.0), items());
        assert_eq!(m.selected, Some(0));
        assert_eq!(m.on_key(Some(Key::Down)), MenuStep::Changed);
        assert_eq!(m.selected, Some(2), "Rename is disabled");
        m.on_key(Some(Key::Down));
        m.on_key(Some(Key::Down));
        assert_eq!(m.selected, Some(0), "wraps");
        m.on_key(Some(Key::Up));
        assert_eq!(m.selected, Some(3));
        m.on_key(Some(Key::Home));
        assert_eq!(m.selected, Some(0));
        m.on_key(Some(Key::End));
        assert_eq!(m.selected, Some(3));
    }

    #[test]
    fn enter_runs_the_highlighted_entry_and_escape_closes() {
        let mut m = Menu::new((0.0, 0.0), items());
        assert_eq!(m.on_key(Some(Key::Enter)), MenuStep::Run(0));
        m.selected = Some(1);
        assert_eq!(
            m.on_key(Some(Key::Enter)),
            MenuStep::Idle,
            "a disabled entry never runs"
        );
        assert_eq!(m.on_key(Some(Key::Escape)), MenuStep::Close);
        assert_eq!(m.on_key(Some(Key::Char('x'))), MenuStep::Idle);
        assert!(
            !m.hover(1) && m.hover(2) && !m.hover(2),
            "hover moves the highlight onto enabled entries only"
        );
    }

    #[test]
    fn a_menu_with_nothing_enabled_highlights_nothing() {
        let mut m = Menu::new(
            (0.0, 0.0),
            vec![MenuItem::ui("x", UiAction::Quit).unless(false, "no")],
        );
        assert_eq!(m.selected, None);
        m.on_key(Some(Key::Down));
        assert_eq!(m.selected, None);
        assert_eq!(m.on_key(Some(Key::Enter)), MenuStep::Idle);
    }

    #[test]
    fn the_menu_opens_down_right_flips_at_the_edges_and_never_leaves_the_window() {
        let win = Rect::new(0.0, 0.0, 800.0, 600.0);
        let m = Menu::new((100.0, 100.0), items());
        let g = m.geom(win, 1.0);
        assert_eq!((g.panel.x, g.panel.y), (100.0, 100.0));
        assert_eq!(g.rows.len(), 4);
        assert!(
            g.rows[3].y - (g.rows[2].y + g.rows[2].h) >= 6.0,
            "the separator opens a gap above Close"
        );
        let flipped = Menu::new((790.0, 590.0), items()).geom(win, 1.0);
        assert!(
            flipped.panel.x + flipped.panel.w <= 800.0
                && flipped.panel.y + flipped.panel.h <= 600.0
        );
        assert!(
            flipped.panel.x < 790.0 && flipped.panel.y < 590.0,
            "flipped up and left of the anchor"
        );
        for s in [1.0f32, 1.5, 2.65] {
            for (w, h) in [(300.0, 200.0), (120.0, 90.0)] {
                for anchor in [(0.0, 0.0), (w * s, h * s), (w * s / 2.0, h * s / 2.0)] {
                    let win = Rect::new(0.0, 0.0, w * s, h * s);
                    let g = Menu::new(anchor, items()).geom(win, s);
                    assert!(
                        g.panel.x >= 0.0
                            && g.panel.y >= 0.0
                            && g.panel.x + g.panel.w <= win.w + 0.5
                            && g.panel.y + g.panel.h <= win.h + 0.5,
                        "{g:?} in {win:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_pointer_finds_the_entry_under_it() {
        let g = Menu::new((50.0, 50.0), items()).geom(Rect::new(0.0, 0.0, 800.0, 600.0), 1.0);
        let r = g.rows[2];
        assert_eq!(g.item_at(r.x + 5.0, r.y + 5.0), Some(2));
        assert_eq!(g.item_at(1.0, 1.0), None);
    }
}
