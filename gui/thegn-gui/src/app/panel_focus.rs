//! Keyboard focus for the right panel, and the focus ring across regions.
//!
//! The panel lists one worktree's changes, pull request and CI. With the
//! keyboard on it, one *item* is current: the "Open full diff" button, a git
//! sync button, a changed file, the pull request, or a CI run. Up and Down walk
//! the items in reading order, across the section boundaries; Page Up and Page
//! Down jump a section; Enter does what a click on the item does.
//!
//! Everything here is pure: the panel's contents in, an item or an action out.
//! The view paints the ring on [`PanelItem`]s through [`hit_of`] and the app
//! maps a click back through [`item_of_hit`], so a pointer and the keyboard
//! reach the same item by construction.


use crate::actions::{PanelKey, UiAction};
use crate::app::{App, Effect, Focus, PanelState};
use crate::surfaces::SurfaceHit;

/// Changed files the panel lists before "+N more".
pub const MAX_FILES: usize = 14;
/// CI runs the panel lists.
pub const MAX_RUNS: usize = 8;

/// `SurfaceHit::PanelRow` numbers at or above this are CI runs, below are files.
const RUN_ROW_BASE: u16 = 100;

/// One thing the keyboard can be on in the panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PanelItem {
    /// The "Open full diff…" button.
    Diff,
    /// Fetch (0), Pull (1) or Push (2).
    Sync(u8),
    /// "Unstage all" (listed only while something is staged).
    UnstageAll,
    /// Changed file `n`, as listed.
    File(u16),
    /// The pull request.
    Pr,
    /// CI run `n`, as listed.
    Run(u16),
}

/// The panel's sections, in reading order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Section {
    Changes,
    PullRequest,
    Ci,
}

impl PanelItem {
    fn section(self) -> Section {
        match self {
            Self::Diff | Self::Sync(_) | Self::UnstageAll | Self::File(_) => Section::Changes,
            Self::Pr => Section::PullRequest,
            Self::Run(_) => Section::Ci,
        }
    }
}

/// Every item the panel shows for `state`, in reading order. An empty list when
/// the panel has nothing to act on yet (no worktree, still loading).
pub fn items(state: Option<&PanelState>) -> Vec<PanelItem> {
    let Some(PanelState::Ready(data)) = state else {
        return Vec::new();
    };
    let mut v = vec![
        PanelItem::Diff,
        PanelItem::Sync(0),
        PanelItem::Sync(1),
        PanelItem::Sync(2),
    ];
    if let Ok(files) = &data.git {
        if files.iter().any(crate::net::GitFile::is_staged) {
            v.push(PanelItem::UnstageAll);
        }
        v.extend((0..files.len().min(MAX_FILES)).map(|i| PanelItem::File(i as u16)));
    }
    if matches!(data.pr, Ok(Some(_))) {
        v.push(PanelItem::Pr);
    }
    if let Ok(runs) = &data.ci {
        v.extend((0..runs.len().min(MAX_RUNS)).map(|i| PanelItem::Run(i as u16)));
    }
    v
}

/// The hit an item is painted under: its buttons keep their codes, and the
/// rows the panel gained for the keyboard have their own.
pub fn hit_of(item: PanelItem) -> SurfaceHit {
    match item {
        PanelItem::Diff => SurfaceHit::Action(8),
        PanelItem::Sync(i) => SurfaceHit::Action(10 + i),
        PanelItem::Pr => SurfaceHit::Action(13),
        PanelItem::UnstageAll => SurfaceHit::Action(14),
        PanelItem::File(i) => SurfaceHit::PanelRow(i),
        PanelItem::Run(i) => SurfaceHit::PanelRow(RUN_ROW_BASE + i),
    }
}

/// The item a hit names: [`hit_of`]'s inverse.
pub fn item_of_hit(h: SurfaceHit) -> Option<PanelItem> {
    match h {
        SurfaceHit::Action(8) => Some(PanelItem::Diff),
        SurfaceHit::Action(n @ 10..=12) => Some(PanelItem::Sync(n - 10)),
        SurfaceHit::Action(13) => Some(PanelItem::Pr),
        SurfaceHit::Action(14) => Some(PanelItem::UnstageAll),
        SurfaceHit::PanelRow(n) if n >= RUN_ROW_BASE => Some(PanelItem::Run(n - RUN_ROW_BASE)),
        SurfaceHit::PanelRow(n) => Some(PanelItem::File(n)),
        _ => None,
    }
}

/// What activating an item does. A file opens the full diff (the list loads
/// from the top: a file's own place in it is the diff surface's business).
pub fn action_of(item: PanelItem) -> UiAction {
    match item {
        PanelItem::Diff | PanelItem::File(_) => UiAction::ShowDiff,
        PanelItem::Sync(0) => UiAction::GitFetch,
        PanelItem::Sync(1) => UiAction::GitPull,
        PanelItem::Sync(_) => UiAction::GitPush,
        PanelItem::Pr => UiAction::OpenPr,
        PanelItem::UnstageAll => UiAction::GitUnstageAll,
        PanelItem::Run(_) => UiAction::OpenCi,
    }
}

/// The index the cursor moves to on `key`, from `cur`, over `items`. Walking
/// stops at either end; sections are never wrapped around.
pub fn moved(items: &[PanelItem], cur: usize, key: PanelKey) -> usize {
    if items.is_empty() {
        return 0;
    }
    let last = items.len() - 1;
    let cur = cur.min(last);
    match key {
        PanelKey::Down => (cur + 1).min(last),
        PanelKey::Up => cur.saturating_sub(1),
        PanelKey::First => 0,
        PanelKey::Last => last,
        PanelKey::SectionNext => items
            .iter()
            .position(|i| i.section() > items[cur].section())
            .unwrap_or(cur),
        PanelKey::SectionPrev => {
            let here = items.get(cur).map(|i| i.section());
            let start = items.iter().position(|i| Some(i.section()) == here);
            match start {
                Some(s) if s < cur => s,
                Some(s) if s > 0 => items
                    .iter()
                    .position(|i| i.section() == items[s - 1].section())
                    .unwrap_or(cur),
                _ => cur,
            }
        }
        PanelKey::Activate
        | PanelKey::Stage
        | PanelKey::Unstage
        | PanelKey::Discard
        | PanelKey::Menu => cur,
    }
}

/// Which region of the window the keyboard is in, as far as moving between
/// regions is concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Regions {
    /// The sidebar is showing.
    pub sidebar: bool,
    /// There is a pane to focus.
    pub center: bool,
    /// The panel is showing.
    pub panel: bool,
}

/// The region after (`forward`) or before `from` in the ring sidebar, panes,
/// panel, skipping the ones that are not there. `from` itself when no other
/// region exists.
pub fn next_region(from: Focus, regions: Regions, forward: bool) -> Focus {
    const RING: [Focus; 3] = [Focus::Sidebar, Focus::Center, Focus::Panel];
    let there = |f: Focus| match f {
        Focus::Sidebar => regions.sidebar,
        Focus::Center => regions.center,
        Focus::Panel => regions.panel,
    };
    let at = RING.iter().position(|f| *f == from).unwrap_or(0);
    (1..RING.len())
        .map(|step| {
            let i = if forward {
                (at + step) % RING.len()
            } else {
                (at + RING.len() - step) % RING.len()
            };
            RING[i]
        })
        .find(|f| there(*f))
        .unwrap_or(from)
}

impl App {
    /// The panel's items for the worktree it shows.
    pub(crate) fn panel_items(&self) -> Vec<PanelItem> {
        items(self.panel_worktree().and_then(|w| self.panel.get(&w)))
    }

    /// The item the keyboard is on, when it is in the panel.
    pub fn panel_focus_item(&self) -> Option<PanelItem> {
        if self.focus != Focus::Panel {
            return None;
        }
        let items = self.panel_items();
        items
            .get(self.panel_cursor.min(items.len().saturating_sub(1)))
            .copied()
    }

    /// The hit of [`Self::panel_focus_item`], for the focus ring and the a11y tree.
    pub fn panel_focus_hit(&self) -> Option<SurfaceHit> {
        self.panel_focus_item().map(hit_of)
    }

    /// Whether the panel is on screen at all (not hidden, not squeezed out by a
    /// fullscreen pane).
    pub(super) fn panel_present(&self) -> bool {
        self.panel_visible && self.layout().panel.is_some()
    }

    /// `focus-panel`: show the panel if it is hidden and give it the keyboard.
    pub(super) fn focus_panel(&mut self, fx: &mut Vec<Effect>) {
        self.focus_panel_with(fx, false);
    }

    /// [`Self::focus_panel`]; `whole_window` is the narrow-window masthead
    /// button, for which the panel takes the whole window when it is the zone
    /// shown, so the keyboard's "is there room beside the panes" check is
    /// skipped.
    fn focus_panel_with(&mut self, fx: &mut Vec<Effect>, whole_window: bool) {
        if self.panel_worktree().is_none() {
            self.notice = Some("panel: select a worktree first".into());
            self.damage.statusbar = true;
            self.urgent = true;
            return;
        }
        let fullscreen = self.session.zoom() == thegn_ui_core::center::Grow::Fullscreen;
        if !self.panel_visible && !fullscreen {
            // Not in fullscreen: the panel has no room there, and showing it
            // would only silently flip the saved preference for later.
            self.panel_visible = true;
            self.motion.panel_shown(self.now);
            self.geometry();
            self.sync_panel(fx);
        }
        // A window too narrow for every zone shows the panel on its own, over
        // the whole window, so the "room beside the panes" check cannot apply.
        let whole_window = whole_window || self.is_narrow();
        if !whole_window && !self.panel_present() {
            // A narrow window (or a fullscreen pane) leaves no room for it.
            self.notice = Some("panel: no room for it in this window".into());
            self.damage.statusbar = true;
            self.urgent = true;
            return;
        }
        self.focus = Focus::Panel;
        self.reveal_panel_cursor();
        self.input_chrome();
    }

    /// The masthead sidebar / panel button (and `toggle-sidebar` /
    /// `toggle-panel`) in a window narrow enough to show one zone at a time.
    /// Hiding a zone that is not on screen would change nothing visible, so the
    /// button instead brings the zone up and gives it the keyboard, and a press
    /// while it is up returns to the panes. A pointer- or touch-only user can
    /// therefore always reach the sidebar and always get back.
    pub(super) fn narrow_toggle(&mut self, zone: Focus, fx: &mut Vec<Effect>) {
        let up = self.focus == zone
            && match zone {
                Focus::Sidebar => self.sidebar_shown(),
                Focus::Panel => self.panel_shown(),
                Focus::Center => true,
            };
        if up {
            self.narrow_return();
            return;
        }
        match zone {
            Focus::Panel => self.focus_panel_with(fx, true),
            _ => self.dispatch(UiAction::FocusSidebar, fx),
        }
    }

    /// Back to the panes from the zone a narrow window is showing: the second
    /// press of a toggle and the masthead's "terminal" button both come here.
    pub(super) fn narrow_return(&mut self) {
        self.focus = Focus::Center;
        self.geometry();
        self.input_chrome();
    }

    /// The next (or previous) region of sidebar, panes, panel.
    pub(super) fn focus_region(&mut self, forward: bool, fx: &mut Vec<Effect>) {
        let regions = Regions {
            sidebar: self.sidebar_visible,
            center: !self.tabs.is_empty(),
            panel: self.panel_visible && self.panel_worktree().is_some(),
        };
        let action = match next_region(self.focus, regions, forward) {
            Focus::Sidebar => UiAction::FocusSidebar,
            Focus::Center => UiAction::FocusCenter,
            Focus::Panel => UiAction::FocusPanel,
        };
        self.dispatch(action, fx);
    }

    /// A key while the panel has the keyboard.
    pub(super) fn panel_key(&mut self, key: PanelKey, fx: &mut Vec<Effect>) {
        if self.focus != Focus::Panel {
            return;
        }
        let items = self.panel_items();
        let at = self.panel_cursor.min(items.len().saturating_sub(1));
        if key == PanelKey::Activate {
            if let Some(item) = items.get(at) {
                self.dispatch(action_of(*item), fx);
            }
            return;
        }
        if key == PanelKey::Menu {
            if let Some(PanelItem::File(i)) = items.get(at) {
                let i = usize::from(*i);
                let anchor = self.file_menu_anchor(i);
                self.open_panel_file_menu(i, anchor);
            } else {
                self.notify(
                    crate::surfaces::toast::Level::Info,
                    "the menu is for a changed file: move to one first",
                );
            }
            return;
        }
        if matches!(key, PanelKey::Stage | PanelKey::Unstage | PanelKey::Discard) {
            // These act on a changed file only; anywhere else the key says so.
            match items.get(at) {
                Some(PanelItem::File(i)) => self.panel_file_op(key, usize::from(*i), fx),
                _ => self.notify(
                    crate::surfaces::toast::Level::Info,
                    "stage, unstage and discard act on a changed file: move to one first",
                ),
            }
            return;
        }
        let to = moved(&items, at, key);
        if to != self.panel_cursor {
            self.panel_cursor = to;
            self.reveal_panel_cursor();
            self.input_chrome();
        }
    }

    /// Scroll the panel so the item the keyboard is on is on screen, from
    /// where the last frame put it.
    pub(super) fn reveal_panel_cursor(&mut self) {
        let items = self.panel_items();
        let Some(item) = items.get(self.panel_cursor.min(items.len().saturating_sub(1))) else {
            return;
        };
        // The first item is at the top of the column: show the worktree's
        // title above it too, not just the item.
        if self.panel_cursor == 0 {
            self.panel_scroll.offset.set(0.0);
            return;
        }
        let ext = self.panel_scroll.extent.borrow();
        let Some(&(_, top, h)) = ext.items.iter().find(|(i, _, _)| i == item) else {
            return;
        };
        let want =
            super::panel_scroll::reveal(self.panel_scroll.offset.get(), top, h, ext.viewport_h);
        let next = super::panel_scroll::clamp(want, ext.content_h, ext.viewport_h);
        drop(ext);
        self.panel_scroll.offset.set(next);
    }

    /// Scroll the panel by `dy` physical px (a wheel or touchpad over it).
    pub(super) fn scroll_panel(&mut self, dy: f32) {
        let ext = self.panel_scroll.extent.borrow();
        let next = super::panel_scroll::clamp(
            self.panel_scroll.offset.get() - dy,
            ext.content_h,
            ext.viewport_h,
        );
        drop(ext);
        if next != self.panel_scroll.offset.get() {
            self.panel_scroll.offset.set(next);
            self.input_chrome();
        }
    }

    /// A pointer press on a panel item: the keyboard goes there too.
    pub(super) fn focus_panel_item(&mut self, item: PanelItem) {
        let items = self.panel_items();
        if let Some(at) = items.iter().position(|i| *i == item) {
            self.panel_cursor = at;
        }
        self.focus = Focus::Panel;
        self.reveal_panel_cursor();
        self.input_chrome();
    }

    /// The panel left the screen while it had the keyboard: it goes to the panes
    /// (or the sidebar when there are none).
    pub(super) fn settle_focus(&mut self) {
        // The sidebar was hidden while it had the keyboard (or the last tab
        // closed with it hidden): the keyboard is not on a zone nobody sees.
        // A fullscreen pane takes the window: no side zone has the keyboard.
        let fullscreen = self.session.zoom() == thegn_ui_core::center::Grow::Fullscreen;
        if fullscreen && !self.tabs.is_empty() && self.focus != Focus::Center {
            self.focus = Focus::Center;
            self.input_chrome();
        }
        if self.focus == Focus::Sidebar && !self.sidebar_visible {
            self.focus = Focus::Center;
            self.input_chrome();
        }
        if self.focus == Focus::Panel && !self.panel_present() {
            self.focus = if self.tabs.is_empty() {
                Focus::Sidebar
            } else {
                Focus::Center
            };
            self.input_chrome();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{CiRun, GitFile, PanelData, PrInfo};

    fn data(files: usize, pr: bool, runs: usize) -> PanelState {
        PanelState::Ready(PanelData {
            git: Ok((0..files)
                .map(|i| GitFile {
                    code: " M".into(),
                    path: format!("f{i}.rs"),
                    blob: format!("blob{i}"),
                })
                .collect()),
            index_tree: None,
            pr: Ok(pr.then(|| PrInfo {
                number: 1,
                title: "t".into(),
                state: "OPEN".into(),
                draft: false,
            })),
            ci: Ok((0..runs)
                .map(|i| CiRun {
                    name: format!("r{i}"),
                    state: "success".into(),
                })
                .collect()),
        })
    }

    #[test]
    fn nothing_to_act_on_until_the_panel_is_ready() {
        assert!(items(None).is_empty());
        assert!(items(Some(&PanelState::Loading)).is_empty());
    }

    #[test]
    fn items_follow_the_reading_order_and_the_painted_limits() {
        let v = items(Some(&data(20, true, 11)));
        assert_eq!(
            v[..4],
            [
                PanelItem::Diff,
                PanelItem::Sync(0),
                PanelItem::Sync(1),
                PanelItem::Sync(2)
            ]
        );
        assert_eq!(
            v.iter().filter(|i| matches!(i, PanelItem::File(_))).count(),
            MAX_FILES
        );
        assert_eq!(
            v.iter().filter(|i| matches!(i, PanelItem::Run(_))).count(),
            MAX_RUNS
        );
        let pr = v.iter().position(|i| *i == PanelItem::Pr).unwrap();
        assert_eq!(v[pr - 1], PanelItem::File(MAX_FILES as u16 - 1));
        assert_eq!(v[pr + 1], PanelItem::Run(0));
        assert!(!items(Some(&data(0, false, 0))).contains(&PanelItem::Pr));
    }

    #[test]
    fn a_failed_section_lists_no_rows_but_the_buttons_stay() {
        let v = items(Some(&PanelState::Ready(PanelData {
            git: Err(crate::net::PanelErr::classify(None, None, "down")),
            index_tree: None,
            pr: Err(crate::net::PanelErr::classify(Some(404), None, "none")),
            ci: Err(crate::net::PanelErr::classify(Some(404), None, "none")),
        })));
        assert_eq!(v.len(), 4);
    }

    #[test]
    fn hits_round_trip_for_every_item() {
        for item in items(Some(&data(14, true, 8))) {
            assert_eq!(item_of_hit(hit_of(item)), Some(item), "{item:?}");
        }
        assert_eq!(item_of_hit(SurfaceHit::Action(9)), None);
        assert_eq!(item_of_hit(SurfaceHit::Close), None);
    }

    #[test]
    fn every_item_has_a_distinct_hit() {
        let hits: Vec<_> = items(Some(&data(14, true, 8)))
            .into_iter()
            .map(hit_of)
            .collect();
        for (i, h) in hits.iter().enumerate() {
            assert!(!hits[i + 1..].contains(h), "{h:?} is painted twice");
        }
    }

    #[test]
    fn activation_is_what_a_click_does() {
        assert_eq!(action_of(PanelItem::Diff), UiAction::ShowDiff);
        assert_eq!(action_of(PanelItem::File(3)), UiAction::ShowDiff);
        assert_eq!(action_of(PanelItem::Sync(0)), UiAction::GitFetch);
        assert_eq!(action_of(PanelItem::Sync(1)), UiAction::GitPull);
        assert_eq!(action_of(PanelItem::Sync(2)), UiAction::GitPush);
        assert_eq!(action_of(PanelItem::Pr), UiAction::OpenPr);
        assert_eq!(action_of(PanelItem::Run(1)), UiAction::OpenCi);
    }

    #[test]
    fn up_and_down_walk_rows_across_sections_and_stop_at_the_ends() {
        let v = items(Some(&data(2, true, 1)));
        assert_eq!(moved(&v, 0, PanelKey::Up), 0);
        assert_eq!(moved(&v, 0, PanelKey::Down), 1);
        let last = v.len() - 1;
        assert_eq!(moved(&v, last, PanelKey::Down), last);
        assert_eq!(v[moved(&v, 5, PanelKey::Down)], PanelItem::Pr);
        assert_eq!(moved(&v, 3, PanelKey::Last), last);
        assert_eq!(moved(&v, 3, PanelKey::First), 0);
    }

    #[test]
    fn page_keys_jump_a_section() {
        let v = items(Some(&data(2, true, 2)));
        let pr = v.iter().position(|i| *i == PanelItem::Pr).unwrap();
        let ci = pr + 1;
        assert_eq!(moved(&v, 2, PanelKey::SectionNext), pr);
        assert_eq!(moved(&v, pr, PanelKey::SectionNext), ci);
        assert_eq!(
            moved(&v, ci + 1, PanelKey::SectionNext),
            ci + 1,
            "no section after"
        );
        assert_eq!(
            moved(&v, ci + 1, PanelKey::SectionPrev),
            ci,
            "start of this one"
        );
        assert_eq!(
            moved(&v, ci, PanelKey::SectionPrev),
            pr,
            "then the one before"
        );
        assert_eq!(moved(&v, pr, PanelKey::SectionPrev), 0);
        assert_eq!(moved(&v, 0, PanelKey::SectionPrev), 0);
    }

    #[test]
    fn an_empty_list_never_panics() {
        for k in [
            PanelKey::Down,
            PanelKey::Up,
            PanelKey::First,
            PanelKey::Last,
            PanelKey::SectionNext,
            PanelKey::SectionPrev,
            PanelKey::Activate,
        ] {
            assert_eq!(moved(&[], 0, k), 0);
        }
    }

    #[test]
    fn the_region_ring_skips_what_is_not_shown() {
        let all = Regions {
            sidebar: true,
            center: true,
            panel: true,
        };
        assert_eq!(next_region(Focus::Sidebar, all, true), Focus::Center);
        assert_eq!(next_region(Focus::Center, all, true), Focus::Panel);
        assert_eq!(next_region(Focus::Panel, all, true), Focus::Sidebar);
        assert_eq!(next_region(Focus::Sidebar, all, false), Focus::Panel);
        assert_eq!(next_region(Focus::Panel, all, false), Focus::Center);
        let no_panel = Regions {
            panel: false,
            ..all
        };
        assert_eq!(next_region(Focus::Center, no_panel, true), Focus::Sidebar);
        let only_panel = Regions {
            sidebar: false,
            center: false,
            panel: true,
        };
        assert_eq!(next_region(Focus::Panel, only_panel, true), Focus::Panel);
        assert_eq!(next_region(Focus::Sidebar, only_panel, true), Focus::Panel);
    }
}
