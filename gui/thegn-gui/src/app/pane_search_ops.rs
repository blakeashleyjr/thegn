//! `search-global`: search the history of the panes of the shown worktree that
//! this window has shown.
//!
//! It reuses the command palette as its list (a query line over rows, a
//! selection, Enter to act), in a mode where typing re-runs the search over
//! the panes' retained text instead of filtering commands. Nothing leaves the
//! client: the text is what this client's emulators already hold. See
//! [`crate::surfaces::pane_search`] for what that covers and what the TUI
//! covers beyond it.
//!
//! # Cost
//!
//! Reading a pane's history walks its grid under the emulator's lock, so it is
//! done **once**, when the search opens (and when the scope changes, and at
//! most every [`REFRESH`] after output arrives in a pane, found through the
//! pane's own dirty flag). Typing never reads a pane: it arms one debounce
//! deadline ([`DEBOUNCE`] after the last edit), and when that fires the match
//! runs over the cached text and keeps only the best [`MAX_HITS`]. A closed
//! palette arms nothing and holds nothing.

use std::time::Duration;

use thegn_gfx::pacing::Instant;
use thegn_term::emulator::PaneEmulator;
use thegn_term::input::{Key, Mods};
use thegn_term::rich::RichSnapshot;
use thegn_ui_core::PaneId;
use thegn_ui_core::session::Navigate;

use super::selection::snapshot_text;
use super::session::Outcome;
use super::{App, Effect, Focus, KeyInput, PaletteItem};
use crate::actions::UiAction;
use crate::surfaces::pane_search::{self, MAX_HITS, MAX_LINES_PER_PANE, Scope, Source};
use crate::surfaces::toast::Level;

/// What the search says when there is no pane to start from.
pub const NO_PANE: &str = "Search: focus a pane first";
/// How long after the last edit the match runs.
pub const DEBOUNCE: Duration = Duration::from_millis(60);
/// The longest a pane's new output waits before the cached text is re-read.
pub const REFRESH: Duration = Duration::from_millis(500);

/// The search's cache and its one deadline.
#[derive(Debug, Default)]
pub struct PaneSearchRt {
    sources: Vec<Source>,
    /// Panes the scope covers.
    panes: usize,
    /// Of those, the ones whose text was read (this window has shown them).
    searched: usize,
    /// A pane produced output since the text was read.
    stale: bool,
    /// When the match (and a stale re-read) next runs.
    due: Option<Instant>,
    /// How many times the panes' text was read (a count for tests).
    pub reads: u32,
    /// How many times the match ran (a count for tests).
    pub runs: u32,
}

impl App {
    fn pane_search_open(&self) -> bool {
        self.palette
            .as_ref()
            .is_some_and(|p| p.pane_search.is_some())
    }

    /// `search-global`: open the search over the shown worktree's panes.
    pub(super) fn open_pane_search(&mut self) {
        if self.pair.is_some() || self.dialog.is_some() {
            return;
        }
        if self.input_target_id().is_none() {
            self.notify(Level::Warn, NO_PANE);
            return;
        }
        self.close_search(false);
        self.open_palette_with(Vec::new());
        if let Some(p) = &mut self.palette {
            p.pane_search = Some(Scope::Worktree);
        }
        self.psearch = PaneSearchRt::default();
        self.read_pane_text(Scope::Worktree);
        self.run_pane_search();
    }

    /// Read the text of the panes `scope` covers into the cache. A pane this
    /// window never showed holds no text and is not read.
    fn read_pane_text(&mut self, scope: Scope) {
        let focus = self.input_target_id();
        let mut sources = Vec::new();
        let (mut panes, mut searched) = (0, 0);
        if let Some(group) = self.session.group() {
            let mut add = |tab: Option<usize>, id: PaneId| {
                panes += 1;
                let Some(rt) = self.panes.get(&id).filter(|rt| rt.spawned) else {
                    return;
                };
                // The retained history and the screen; with no history yet (or
                // a full-screen program, which keeps none) just the screen.
                let history = rt.term.lock().scrollback_text(MAX_LINES_PER_PANE, true);
                let lines = history.unwrap_or_else(|| {
                    let mut snap = RichSnapshot::default();
                    rt.term.snapshot_full(&mut snap);
                    snapshot_text(&snap).lines().map(str::to_owned).collect()
                });
                let label = match tab {
                    Some(n) => format!("tab {} · {}", n + 1, rt.display_title()),
                    None => format!("pin · {}", rt.display_title()),
                };
                searched += 1;
                sources.push(Source::new(id, label, lines));
            };
            match scope {
                Scope::Pane => {
                    if let Some(id) = focus {
                        let tab = group.tabs.iter().position(|t| t.panes.contains_key(&id));
                        add(tab, id);
                    }
                }
                Scope::Tab => {
                    if let Some(tab) = group.tabs.get(self.active) {
                        for id in tab.tree.pane_ids() {
                            add(Some(self.active), id);
                        }
                    }
                }
                Scope::Worktree => {
                    for (n, tab) in group.tabs.iter().enumerate() {
                        for id in tab.tree.pane_ids() {
                            add(Some(n), id);
                        }
                    }
                }
            }
        }
        self.psearch.sources = sources;
        self.psearch.panes = panes;
        self.psearch.searched = searched;
        self.psearch.stale = false;
        self.psearch.reads += 1;
    }

    /// Match the palette's query over the cached text and show the best hits.
    fn run_pane_search(&mut self) {
        let Some((scope, query)) = self
            .palette
            .as_ref()
            .and_then(|p| p.pane_search.map(|s| (s, p.query.clone())))
        else {
            return;
        };
        let hits = pane_search::search(&self.psearch.sources, &query, MAX_HITS);
        let caption =
            pane_search::caption(scope, hits.len(), self.psearch.searched, self.psearch.panes);
        let items: Vec<PaletteItem> = hits
            .into_iter()
            .map(|h| PaletteItem {
                label: h.line.clone(),
                search: String::new(),
                hint: Some(h.label),
                action: UiAction::JumpToSearchHit {
                    pane: h.pane,
                    line: h.line,
                    from_tail: h.from_tail,
                },
            })
            .collect();
        self.psearch.runs += 1;
        if let Some(p) = &mut self.palette {
            p.all = items.clone();
            p.items = items;
            p.selected = 0;
            p.top = 0;
            p.caption = Some(caption);
        }
        self.input_chrome();
    }

    /// The query changed: match once, [`DEBOUNCE`] after the last edit.
    pub(super) fn arm_pane_search(&mut self) {
        self.psearch.due = Some(self.now + DEBOUNCE);
    }

    /// A pane produced output while the search is open: its cached text is
    /// stale. Re-read it within [`REFRESH`] (the first output arms it; later
    /// output does not push it out).
    pub(super) fn pane_search_output(&mut self) {
        if !self.pane_search_open() {
            return;
        }
        self.psearch.stale = true;
        self.psearch.due.get_or_insert(self.now + REFRESH);
    }

    /// The search's deadline: armed only while the palette is the search.
    pub(super) fn pane_search_deadline(&self) -> Option<Instant> {
        self.pane_search_open()
            .then_some(self.psearch.due)
            .flatten()
    }

    /// The deadline passed: re-read stale text, then match.
    pub(super) fn fire_pane_search(&mut self, now: Instant) {
        if !self.pane_search_open() {
            // Closed: nothing is armed and nothing is held.
            if self.psearch.due.is_some() || !self.psearch.sources.is_empty() {
                self.psearch.due = None;
                self.psearch.sources = Vec::new();
                self.psearch.stale = false;
            }
            return;
        }
        if self.psearch.due.is_none_or(|due| due > now) {
            return;
        }
        self.psearch.due = None;
        if self.psearch.stale
            && let Some(scope) = self.palette.as_ref().and_then(|p| p.pane_search)
        {
            self.read_pane_text(scope);
        }
        self.run_pane_search();
    }

    /// The search's read and match counts (reads of pane text, runs of the
    /// match), for tests.
    pub fn pane_search_counts(&self) -> (u32, u32) {
        (self.psearch.reads, self.psearch.runs)
    }

    /// Alt+S widens the scope, Alt+Shift+S narrows it (the TUI's Tab and
    /// Shift+Tab, which the palette already spends on its selection).
    /// Returns whether the key was that.
    pub(super) fn pane_search_key(&mut self, k: &KeyInput) -> bool {
        let Some(scope) = self.palette.as_ref().and_then(|p| p.pane_search) else {
            return false;
        };
        let is_s = matches!(k.key, Some(Key::Char('s' | 'S')));
        if !is_s
            || !k.mods.contains(Mods::ALT)
            || k.mods.contains(Mods::CTRL)
            || k.mods.contains(Mods::SUPER)
        {
            return false;
        }
        let next = if k.mods.contains(Mods::SHIFT) {
            scope.narrow()
        } else {
            scope.widen()
        };
        if let Some(p) = &mut self.palette {
            p.pane_search = Some(next);
        }
        self.read_pane_text(next);
        self.psearch.due = None;
        self.run_pane_search();
        true
    }

    /// Enter on a hit: show its pane (a tab switch when it is in another) and
    /// scroll its history to the line.
    pub(super) fn jump_to_search_hit(
        &mut self,
        pane: PaneId,
        line: &str,
        from_tail: usize,
        fx: &mut Vec<Effect>,
    ) {
        if !self.panes.contains_key(&pane) {
            self.notify(Level::Warn, "Search: that pane is gone");
            return;
        }
        self.drawer.focused = false;
        if self.session.pin_strip().panes.contains(&pane) {
            self.focus_pin(pane, fx);
        } else if self.session.model().pane(pane).is_some() {
            self.clear_focused_pin();
            self.session.navigate(Navigate::KeyboardPane(pane));
            self.focus = Focus::Center;
            self.finish(Outcome::default(), fx);
        } else {
            self.notify(Level::Warn, "Search: that pane is gone");
            return;
        }
        let offset = self
            .panes
            .get(&pane)
            .and_then(|rt| rt.term.lock().locate_line_span(line, from_tail))
            .map(|(offset, _, _)| offset);
        if let Some(offset) = offset {
            self.scroll_to_offset(pane, offset);
        }
        self.damage.panes.insert(pane);
        self.input_chrome();
    }
}
