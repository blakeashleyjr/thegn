//! The pairing confirmation: a modal that shows the full origin a pairing
//! link would pair with and waits for an explicit answer.
//!
//! A `#pair=<code>&api=<origin>` link that names a daemon this browser has not
//! chosen must not pair silently: redeeming sends the code to that origin,
//! remembers it as the default, and from then on types the user's keystrokes
//! into whatever it serves. The decision whether to ask is the pure
//! `thegn_client::platform::decide_pairing`; this module is the asking.
//!
//! The modal is operable from the keyboard and the pointer, and **cancel is
//! the default**: Enter on a fresh prompt cancels. Accepting takes a
//! deliberate move (Tab/arrows to "Pair", then Enter) or a click on "Pair". Every
//! key is swallowed while it is open, so nothing reaches a pane.
//!
//! It is a security prompt, so **both buttons are always on screen**: in a
//! window too short for the whole text (a phone, a small embedded canvas) the
//! box shrinks to fit, the buttons stay pinned to its bottom, and the text
//! above them scrolls (wheel, PageUp / PageDown) with a "more below" marker.

use thegn_gfx::Rect;
use thegn_term::input::Key;

use super::{App, Effect, KeyInput};

/// Characters of the origin shown per line. The origin is wrapped, never
/// truncated: the user must be able to read all of it.
pub const ORIGIN_WRAP: usize = 48;

/// The two answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    /// Do not pair. The default.
    Cancel,
    /// Pair and remember this origin.
    Pair,
}

impl Choice {
    fn other(self) -> Self {
        match self {
            Self::Cancel => Self::Pair,
            Self::Pair => Self::Cancel,
        }
    }
}

/// What a key did to the prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Still open.
    Pending,
    /// Answered: `true` pairs.
    Decided(bool),
}

/// An open confirmation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairPrompt {
    /// The full origin, verbatim.
    pub origin: String,
    /// Short reasons for care.
    pub warnings: Vec<String>,
    /// The highlighted button.
    pub choice: Choice,
    /// The button under the pointer.
    pub hover: Option<Choice>,
    /// How far the text is scrolled, physical px (always 0 unless it overflows).
    pub scroll: u32,
}

impl PairPrompt {
    /// A fresh prompt, with cancel highlighted.
    pub fn new(origin: String, warnings: Vec<String>) -> Self {
        Self {
            origin,
            warnings,
            choice: Choice::Cancel,
            hover: None,
            scroll: 0,
        }
    }

    /// The origin split into display lines.
    pub fn origin_lines(&self) -> Vec<String> {
        wrap(&self.origin, ORIGIN_WRAP)
    }

    /// This prompt's layout in `window` at `scale`.
    pub fn geom(&self, window: Rect, scale: f32) -> PairGeom {
        geom_scrolled(
            window,
            scale,
            self.origin_lines().len(),
            self.warnings.len(),
            self.scroll as f32,
        )
    }

    /// Apply a key. Escape cancels; Enter takes the highlighted button;
    /// Tab and the arrows move the highlight. Everything else is ignored.
    pub fn on_key(&mut self, key: Option<Key>) -> Outcome {
        match key {
            Some(Key::Escape) => Outcome::Decided(false),
            Some(Key::Enter) => Outcome::Decided(self.choice == Choice::Pair),
            Some(Key::Tab | Key::Left | Key::Right | Key::Up | Key::Down) => {
                self.choice = self.choice.other();
                Outcome::Pending
            }
            _ => Outcome::Pending,
        }
    }

    /// A left press at `(x, y)`: a button answers; a press outside the box
    /// cancels (as it does for the palette); a press inside it does nothing.
    pub fn on_press(&self, g: &PairGeom, x: f32, y: f32) -> Outcome {
        if contains(&g.accept, x, y) {
            Outcome::Decided(true)
        } else if contains(&g.cancel, x, y) || !contains(&g.panel, x, y) {
            Outcome::Decided(false)
        } else {
            Outcome::Pending
        }
    }

    /// The button under `(x, y)`.
    pub fn button_at(g: &PairGeom, x: f32, y: f32) -> Option<Choice> {
        if contains(&g.accept, x, y) {
            Some(Choice::Pair)
        } else if contains(&g.cancel, x, y) {
            Some(Choice::Cancel)
        } else {
            None
        }
    }
}

fn contains(r: &Rect, x: f32, y: f32) -> bool {
    x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h
}

/// Split `s` into lines of at most `width` characters.
pub fn wrap(s: &str, width: usize) -> Vec<String> {
    let chars: Vec<char> = s.chars().collect();
    if chars.is_empty() {
        return vec![String::new()];
    }
    chars
        .chunks(width.max(1))
        .map(|c| c.iter().collect())
        .collect()
}

/// Where everything in the modal goes (physical px).
#[derive(Clone, Debug, PartialEq)]
pub struct PairGeom {
    /// The whole box.
    pub panel: Rect,
    /// The heading line.
    pub title: Rect,
    /// One rect per origin line.
    pub origin: Vec<Rect>,
    /// One rect per warning.
    pub warnings: Vec<Rect>,
    /// The explanatory line.
    pub note: Rect,
    /// The Cancel button.
    pub cancel: Rect,
    /// The Pair button.
    pub accept: Rect,
    /// The viewport the text scrolls in (title, origin, warnings, note).
    pub body: Rect,
    /// The scroll offset in force, physical px (clamped to `max_scroll`).
    pub scroll: f32,
    /// How far the text can scroll; 0 when it all fits.
    pub max_scroll: f32,
}

impl PairGeom {
    /// Whether `r` (one of the text rects) is fully inside the viewport and
    /// so drawn; partly scrolled-out lines are skipped, not clipped.
    pub fn shows(&self, r: &Rect) -> bool {
        r.y >= self.body.y - 0.5 && r.y + r.h <= self.body.y + self.body.h + 0.5
    }

    /// Whether there is more text below the viewport.
    pub fn more_below(&self) -> bool {
        self.scroll + 0.5 < self.max_scroll
    }
}

const W: f32 = 560.0;
const PAD: f32 = 20.0;
const TITLE_H: f32 = 28.0;
const ORIGIN_H: f32 = 22.0;
const WARN_H: f32 = 20.0;
const NOTE_H: f32 = 22.0;
const BUTTON_H: f32 = 36.0;
const GAP: f32 = 10.0;
/// The least space left between the box and the window's edge (logical px).
const EDGE: f32 = 8.0;

/// [`geom_scrolled`] at the top of the text.
pub fn geom(window: Rect, s: f32, origin_lines: usize, warnings: usize) -> PairGeom {
    geom_scrolled(window, s, origin_lines, warnings, 0.0)
}

/// Lay the modal out for `origin_lines` origin lines and `warnings` warnings,
/// the text scrolled by `scroll` physical px. Pure, so the hit test and the
/// drawing agree. The box never leaves the window: when the whole text does
/// not fit it is shortened to the window, the buttons stay at its bottom and
/// the text scrolls above them.
pub fn geom_scrolled(
    window: Rect,
    s: f32,
    origin_lines: usize,
    warnings: usize,
    scroll: f32,
) -> PairGeom {
    let w = (W * s).min(window.w - 32.0 * s).max(0.0).round();
    let x = (window.x + (window.w - w) / 2.0).round();
    let pad = (PAD * s).round();
    let inner = (w - 2.0 * pad).max(0.0);
    let n_origin = origin_lines.max(1) as f32;
    let n_warn = warnings as f32;
    let body_full = TITLE_H * s
        + GAP * s
        + n_origin * ORIGIN_H * s
        + if warnings > 0 {
            GAP * s + n_warn * WARN_H * s
        } else {
            0.0
        }
        + GAP * s
        + NOTE_H * s;
    let bh = (BUTTON_H * s).round();
    let footer = GAP * s * 1.5 + bh;
    let h_full = pad + body_full + footer + pad;
    let edge = (EDGE * s).round();
    let h = h_full.min((window.h - 2.0 * edge).max(0.0)).round();
    let y = (window.y + 80.0 * s)
        .round()
        .min(window.y + window.h - edge - h)
        .max(window.y);
    let body_h = (h - 2.0 * pad - footer).max(0.0);
    let max_scroll = (body_full - body_h).max(0.0).ceil();
    let scroll = scroll.clamp(0.0, max_scroll).round();
    let body = Rect::new(x + pad, y + pad, inner, body_h.floor());
    let mut cy = y + pad - scroll;
    let title = Rect::new(x + pad, cy, inner, (TITLE_H * s).round());
    cy += TITLE_H * s + GAP * s;
    let origin = (0..origin_lines.max(1))
        .map(|i| {
            Rect::new(
                x + pad,
                (cy + i as f32 * ORIGIN_H * s).round(),
                inner,
                (ORIGIN_H * s).round(),
            )
        })
        .collect();
    cy += n_origin * ORIGIN_H * s;
    let mut warn_rects = Vec::new();
    if warnings > 0 {
        cy += GAP * s;
        warn_rects = (0..warnings)
            .map(|i| {
                Rect::new(
                    x + pad,
                    (cy + i as f32 * WARN_H * s).round(),
                    inner,
                    (WARN_H * s).round(),
                )
            })
            .collect();
        cy += n_warn * WARN_H * s;
    }
    cy += GAP * s;
    let note = Rect::new(x + pad, cy.round(), inner, (NOTE_H * s).round());
    // The buttons are pinned to the box's bottom whatever the text does.
    let by = (y + h - pad - bh).round();
    let gap = (GAP * s).round();
    let bw = ((inner - gap) / 2.0).floor().max(0.0);
    let cancel = Rect::new(x + pad, by, bw, bh);
    let accept = Rect::new(cancel.x + bw + gap, by, bw, bh);
    PairGeom {
        panel: Rect::new(x, y, w, h),
        title,
        origin,
        warnings: warn_rects,
        note,
        cancel,
        accept,
        body,
        scroll,
        max_scroll,
    }
}

impl App {
    /// Open the confirmation for `origin`. Cancel is highlighted. Any open
    /// palette is dismissed: the question comes first.
    pub(super) fn open_pair_prompt(&mut self, origin: String, warnings: Vec<String>) {
        self.palette = None;
        self.pair = Some(PairPrompt::new(origin, warnings));
        self.motion
            .palette_opened(self.now);
        self.input_chrome();
    }

    /// Scroll the prompt's text by `delta` physical px (positive: down),
    /// clamped to what overflows. A no-op when it all fits.
    pub fn pair_scroll(&mut self, delta: f32) {
        let Some(prompt) = self.pair.as_ref() else {
            return;
        };
        let max = geom_scrolled(
            self.layout().window,
            self.scale,
            prompt.origin_lines().len(),
            prompt.warnings.len(),
            0.0,
        )
        .max_scroll;
        let next = (prompt.scroll as f32 + delta).clamp(0.0, max).round() as u32;
        if let Some(prompt) = self.pair.as_mut()
            && prompt.scroll != next
        {
            prompt.scroll = next;
            self.input_chrome();
        }
    }

    /// Keys while the prompt is open. Always consumed.
    pub(super) fn pair_key(&mut self, k: &KeyInput, fx: &mut Vec<Effect>) {
        if matches!(k.key, Some(Key::PageUp | Key::PageDown)) {
            let page = self.pair.as_ref().map_or(0.0, |p| {
                p.geom(self.layout().window, self.scale).body.h * 0.8
            });
            self.pair_scroll(if matches!(k.key, Some(Key::PageDown)) {
                page
            } else {
                -page
            });
            return;
        }
        let Some(prompt) = self.pair.as_mut() else {
            return;
        };
        let before = prompt.choice;
        match prompt.on_key(k.key) {
            Outcome::Decided(accept) => self.resolve_pair(accept, fx),
            Outcome::Pending => {
                if prompt.choice != before {
                    self.input_chrome();
                }
            }
        }
    }

    /// A pointer press while the prompt is open. Always consumed.
    pub(super) fn pair_press(&mut self, left: bool, x: f32, y: f32, fx: &mut Vec<Effect>) {
        let Some(prompt) = self.pair.as_ref() else {
            return;
        };
        let g = prompt.geom(self.layout().window, self.scale);
        // Only the primary button answers; others are ignored, not "outside".
        if !left {
            return;
        }
        if let Outcome::Decided(accept) = prompt.on_press(&g, x, y) {
            self.resolve_pair(accept, fx);
        }
    }

    /// Pointer motion while the prompt is open: hover feedback.
    pub(super) fn pair_hover(&mut self, x: f32, y: f32) {
        let Some(prompt) = self.pair.as_ref() else {
            return;
        };
        let g = prompt.geom(self.layout().window, self.scale);
        let over = PairPrompt::button_at(&g, x, y);
        if let Some(prompt) = self.pair.as_mut()
            && prompt.hover != over
        {
            prompt.hover = over;
            self.input_chrome();
        }
    }

    /// Close the prompt and tell the shell the answer.
    fn resolve_pair(&mut self, accept: bool, fx: &mut Vec<Effect>) {
        if self.pair.take().is_some() {
            fx.push(Effect::PairDecision(accept));
            self.notice = Some(if accept {
                "pairing…".into()
            } else {
                "pairing cancelled".into()
            });
            self.damage.statusbar = true;
            self.input_chrome();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use thegn_term::input::Mods;

    use crate::app::UiEvent;
    use crate::net::NetEvent;
    use crate::theme::Theme;

    fn win() -> Rect {
        Rect::new(0.0, 0.0, 1600.0, 1000.0)
    }

    fn prompt() -> PairPrompt {
        PairPrompt::new(
            "https://evil.example".into(),
            vec!["not encrypted (http)".into()],
        )
    }

    #[test]
    fn a_fresh_prompt_defaults_to_cancel_on_enter() {
        let mut p = prompt();
        assert_eq!(p.choice, Choice::Cancel);
        assert_eq!(p.on_key(Some(Key::Enter)), Outcome::Decided(false));
    }

    #[test]
    fn accepting_takes_a_deliberate_move_then_enter() {
        for mv in [Key::Tab, Key::Right, Key::Left, Key::Up, Key::Down] {
            let mut p = prompt();
            assert_eq!(p.on_key(Some(mv)), Outcome::Pending);
            assert_eq!(p.choice, Choice::Pair);
            assert_eq!(p.on_key(Some(Key::Enter)), Outcome::Decided(true));
        }
        // Moving twice is back to the default.
        let mut p = prompt();
        p.on_key(Some(Key::Tab));
        p.on_key(Some(Key::Tab));
        assert_eq!(p.on_key(Some(Key::Enter)), Outcome::Decided(false));
        // No single letter accepts, and Escape always cancels.
        for c in ['y', 'Y', 'p', ' '] {
            let mut p = prompt();
            assert_eq!(p.on_key(Some(Key::Char(c))), Outcome::Pending, "{c}");
        }
        let mut p = prompt();
        p.on_key(Some(Key::Tab));
        assert_eq!(p.on_key(Some(Key::Escape)), Outcome::Decided(false));
        assert_eq!(prompt().on_key(None), Outcome::Pending);
    }

    #[test]
    fn buttons_answer_a_click_and_outside_cancels() {
        let p = prompt();
        let g = p.geom(win(), 1.0);
        let at = |r: &Rect| (r.x + r.w / 2.0, r.y + r.h / 2.0);
        let (ax, ay) = at(&g.accept);
        let (cx, cy) = at(&g.cancel);
        assert_eq!(p.on_press(&g, ax, ay), Outcome::Decided(true));
        assert_eq!(p.on_press(&g, cx, cy), Outcome::Decided(false));
        // Outside the box cancels; the box's own text area does nothing.
        assert_eq!(p.on_press(&g, 2.0, 2.0), Outcome::Decided(false));
        let (tx, ty) = at(&g.title);
        assert_eq!(p.on_press(&g, tx, ty), Outcome::Pending);
        assert_eq!(PairPrompt::button_at(&g, ax, ay), Some(Choice::Pair));
        assert_eq!(PairPrompt::button_at(&g, cx, cy), Some(Choice::Cancel));
        assert_eq!(PairPrompt::button_at(&g, tx, ty), None);
    }

    #[test]
    fn the_origin_is_wrapped_never_truncated() {
        let long = format!("https://{}.example", "a".repeat(100));
        let lines = wrap(&long, ORIGIN_WRAP);
        assert_eq!(lines.concat(), long);
        assert!(lines.iter().all(|l| l.chars().count() <= ORIGIN_WRAP));
        assert_eq!(wrap("", 10), [""]);
        assert_eq!(wrap("abc", 0), ["a", "b", "c"]);
        let p = PairPrompt::new(long.clone(), vec![]);
        assert_eq!(p.origin_lines().concat(), long);
    }

    #[test]
    fn the_layout_stays_inside_the_window_and_the_buttons_do_not_overlap() {
        for (lines, warns) in [(1, 0), (1, 3), (6, 4)] {
            for s in [1.0_f32, 2.0] {
                let g = geom(win(), s, lines, warns);
                let inside = |r: &Rect| {
                    r.x >= g.panel.x
                        && r.x + r.w <= g.panel.x + g.panel.w + 0.5
                        && r.y >= g.panel.y
                        && r.y + r.h <= g.panel.y + g.panel.h + 0.5
                };
                for r in [&g.title, &g.note, &g.cancel, &g.accept]
                    .into_iter()
                    .chain(&g.origin)
                    .chain(&g.warnings)
                {
                    assert!(inside(r), "{lines}/{warns}@{s}: {r:?} not in {:?}", g.panel);
                }
                assert_eq!((g.origin.len(), g.warnings.len()), (lines, warns));
                assert!(g.cancel.x + g.cancel.w <= g.accept.x, "buttons overlap");
                assert!(g.panel.x + g.panel.w <= win().w);
            }
        }
        // A narrow window shrinks the box rather than overflowing it.
        let g = geom(Rect::new(0.0, 0.0, 300.0, 600.0), 1.0, 2, 0);
        assert!(g.panel.w <= 300.0 - 32.0 + 0.5);
    }

    /// G8 #6: at 360x247 logical the box used to hang below the window with both
    /// buttons off-screen. A security prompt must always be answerable.
    #[test]
    fn both_buttons_stay_on_screen_and_clickable_in_a_small_window() {
        for s in [1.0f32, 1.5, 2.0, 2.65] {
            let win = Rect::new(0.0, 0.0, (360.0 * s).round(), (247.0 * s).round());
            for (lines, warns) in [(1, 0), (2, 1), (4, 3), (6, 4)] {
                let p = PairPrompt::new(
                    "https://example.com:8443/".repeat(lines * 2),
                    vec!["not encrypted (http)".into(); warns],
                );
                let g = geom_scrolled(win, s, lines, warns, 0.0);
                let inside = |r: &Rect| {
                    r.x >= 0.0 && r.y >= 0.0 && r.x + r.w <= win.w + 0.5 && r.y + r.h <= win.h + 0.5
                };
                assert!(
                    inside(&g.panel),
                    "{lines}/{warns}@{s}: panel {:?} leaves {win:?}",
                    g.panel
                );
                for (name, b) in [("cancel", g.cancel), ("pair", g.accept)] {
                    assert!(
                        b.w > 0.0 && b.h > 0.0 && inside(&b),
                        "{lines}/{warns}@{s}: {name} {b:?} is not on screen"
                    );
                    assert!(
                        b.y >= g.panel.y && b.y + b.h <= g.panel.y + g.panel.h + 0.5,
                        "{name} inside the box"
                    );
                }
                assert!(g.cancel.x + g.cancel.w <= g.accept.x, "buttons overlap");
                // Both buttons answer a click at their centres.
                let at = |r: &Rect| (r.x + r.w / 2.0, r.y + r.h / 2.0);
                let g2 = p.geom(win, s);
                let (ax, ay) = at(&g2.accept);
                let (cx, cy) = at(&g2.cancel);
                assert_eq!(p.on_press(&g2, ax, ay), Outcome::Decided(true));
                assert_eq!(p.on_press(&g2, cx, cy), Outcome::Decided(false));
            }
        }
    }

    #[test]
    fn overflowing_text_scrolls_above_pinned_buttons_and_the_origin_is_first() {
        let win = Rect::new(0.0, 0.0, 360.0, 247.0);
        let top = geom_scrolled(win, 1.0, 6, 4, 0.0);
        assert!(top.max_scroll > 0.0 && top.more_below());
        assert!(
            top.shows(&top.title) && top.shows(&top.origin[0]),
            "the origin is readable before anything scrolls"
        );
        assert!(!top.shows(&top.note), "the tail starts hidden");
        let end = geom_scrolled(win, 1.0, 6, 4, 1.0e6);
        assert_eq!(end.scroll, end.max_scroll, "scroll clamps");
        assert!(
            !end.more_below() && end.shows(&end.note),
            "the end shows the last line"
        );
        assert_eq!(
            (end.cancel, end.accept),
            (top.cancel, top.accept),
            "buttons do not move with the text"
        );
        // A window with room has nothing to scroll.
        assert_eq!(
            geom(Rect::new(0.0, 0.0, 1600.0, 1000.0), 1.0, 2, 1).max_scroll,
            0.0
        );
    }

    fn app() -> App {
        let mut a = App::new(Theme::default(), false);
        a.update(UiEvent::Resized {
            width: 1600,
            height: 1000,
        });
        a.update(UiEvent::CellSize { w: 10.0, h: 20.0 });
        a.take_damage();
        a
    }

    fn confirm(a: &mut App) {
        a.update(UiEvent::Net(NetEvent::PairConfirm {
            origin: "https://evil.example".into(),
            warnings: vec![],
        }));
    }

    fn decisions(fx: &[Effect]) -> Vec<bool> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::PairDecision(a) => Some(*a),
                _ => None,
            })
            .collect()
    }

    fn key(k: Key) -> UiEvent {
        UiEvent::Key(KeyInput {
            key: Some(k),
            text: None,
            mods: Mods::NONE,
        })
    }

    #[test]
    fn the_app_asks_swallows_input_and_answers_exactly_once() {
        let mut a = app();
        confirm(&mut a);
        assert_eq!(
            a.pair.as_ref().map(|p| p.origin.as_str()),
            Some("https://evil.example")
        );
        // It is an overlay, so the frame is Full.
        assert!(a.overlays().layers);
        // Keys are consumed: no effect reaches a pane or the net.
        let fx = a.update(UiEvent::Key(KeyInput {
            key: Some(Key::Char('x')),
            text: Some("x".into()),
            mods: Mods::NONE,
        }));
        assert!(fx.is_empty() && a.pair.is_some());
        // Default Enter cancels, and the answer is sent once.
        let fx = a.update(key(Key::Enter));
        assert_eq!(decisions(&fx), [false]);
        a.surfaces.toasts.dismiss_all();
        assert!(a.pair.is_none() && !a.overlays().layers);
        let fx = a.update(key(Key::Enter));
        assert!(
            decisions(&fx).is_empty(),
            "an answered prompt answers nothing more"
        );
    }

    #[test]
    fn tab_then_enter_pairs_and_escape_cancels() {
        let mut a = app();
        confirm(&mut a);
        a.update(key(Key::Tab));
        let fx = a.update(key(Key::Enter));
        assert_eq!(decisions(&fx), [true]);
        confirm(&mut a);
        a.update(key(Key::Tab));
        let fx = a.update(key(Key::Escape));
        assert_eq!(decisions(&fx), [false]);
    }

    #[test]
    fn the_pointer_answers_the_prompt() {
        use crate::app::PointerButton;
        let mut a = app();
        confirm(&mut a);
        let g = a.pair.as_ref().unwrap().geom(a.layout().window, a.scale);
        let (x, y) = (g.accept.x + 5.0, g.accept.y + 5.0);
        a.update(UiEvent::PointerMoved { x, y });
        assert_eq!(a.pair.as_ref().unwrap().hover, Some(Choice::Pair));
        a.update(UiEvent::PointerMoved { x: 1.0, y: 1.0 });
        assert_eq!(a.pair.as_ref().unwrap().hover, None);
        a.update(UiEvent::PointerMoved { x, y });
        let fx = a.update(UiEvent::Button {
            button: PointerButton::Left,
            pressed: true,
        });
        assert_eq!(decisions(&fx), [true]);
        // A right click outside is ignored; a left click outside cancels.
        confirm(&mut a);
        a.update(UiEvent::PointerMoved { x: 1.0, y: 1.0 });
        let fx = a.update(UiEvent::Button {
            button: PointerButton::Right,
            pressed: true,
        });
        assert!(decisions(&fx).is_empty() && a.pair.is_some());
        let fx = a.update(UiEvent::Button {
            button: PointerButton::Left,
            pressed: true,
        });
        assert_eq!(decisions(&fx), [false]);
    }

    #[test]
    fn the_palette_cannot_replace_a_pending_question() {
        let mut a = app();
        confirm(&mut a);
        // A palette chord while asked is just a key: swallowed.
        let fx = a.update(UiEvent::Key(KeyInput {
            key: Some(Key::Char('k')),
            text: None,
            mods: Mods::CTRL,
        }));
        assert!(fx.is_empty());
        assert!(a.palette.is_none() && a.pair.is_some());
        let fx = a.update(UiEvent::Action(crate::actions::UiAction::OpenPalette));
        assert!(fx.is_empty());
        assert!(
            a.palette.is_none() && a.pair.is_some(),
            "the question stays on top"
        );
    }

    #[test]
    fn awaiting_approval_is_a_waiting_state_not_a_failure() {
        use crate::net::ConnState;
        let mut a = app();
        a.update(UiEvent::Net(NetEvent::AwaitingApproval));
        assert_eq!(a.conn, ConnState::AwaitingApproval);
        assert_eq!(a.conn.label(), "awaiting approval");
        assert!(a.notice.as_deref().is_some_and(|n| n.contains("approve")));
        // A definite refusal is the failure state.
        a.update(UiEvent::Net(NetEvent::Unauthorized));
        assert!(matches!(a.conn, ConnState::Failed(_)));
    }
}
