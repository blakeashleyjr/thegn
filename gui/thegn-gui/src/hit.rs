//! What the pointer is over.
//!
//! The answer comes from the [`HitMap`](crate::ui::hit_map::HitMap) the view
//! fills **while it paints** — there is no second copy of the geometry here.
//! When the view has painted the current layout the app asks the live map;
//! otherwise (before the first frame, a resize not yet drawn, a headless
//! test) the chrome is built once into a throwaway map with a text system
//! that measures nothing ([`View::dry_hit_map`](crate::view::View::dry_hit_map)).
//! Both go through the same zone code, so they cannot disagree; a test pins it.
//!
//! Precedence is paint order: a modal layer captures everything, then the
//! resize handles and split borders (they straddle zones), then the zones.

use thegn_ui_core::PaneId;

use crate::app::App;
use crate::layout::Layout;
use crate::ui::hit_map::Probe;
use crate::view::{View, hit_stamp};

/// A pane header button.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PaneButton {
    /// Split right.
    SplitRight,
    /// Split down.
    SplitDown,
    /// Close (detach).
    Close,
    /// Observer: fit the grid to the pane.
    Fit,
    /// A narrow header's stand-in for the four buttons (not in [`Self::ALL`]).
    Overflow,
}

impl PaneButton {
    /// In header order.
    pub const ALL: [PaneButton; 4] = [
        PaneButton::Fit,
        PaneButton::SplitRight,
        PaneButton::SplitDown,
        PaneButton::Close,
    ];
}

/// What is under the pointer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash)]
pub enum Hit {
    /// Nothing interactive.
    #[default]
    None,
    /// The masthead.
    Masthead,
    /// The masthead's palette chip.
    MastPalette,
    /// The masthead's sidebar toggle.
    MastSidebar,
    /// The masthead's panel toggle.
    MastPanel,
    /// The masthead's narrow-layout terminal zone selector.
    MastTerminal,
    /// The masthead's "TUI mode" button.
    MastTui,
    /// The sidebar's title row.
    SidebarHeader,
    /// Sidebar row `n` (index into the rows).
    SidebarRow(usize),
    /// The "+" on worktree row `n`.
    SidebarPlus(usize),
    /// Empty sidebar space.
    SidebarEmpty,
    /// The sidebar's resize edge.
    SidebarEdge,
    /// The right panel's resize edge.
    PanelEdge,
    /// The right panel.
    Panel,
    /// Tab `n`.
    Tab(usize),
    /// Tab `n`'s close button.
    TabClose(usize),
    /// The new-tab button.
    NewTab,
    /// Empty tab-bar space.
    TabBar,
    /// A pane's terminal area.
    Pane(PaneId),
    /// A pane in the client's pin strip.
    PinPane(PaneId),
    /// A pane's header strip.
    PaneHeader(PaneId),
    /// A pane's observer/interactive chip.
    PaneMode(PaneId),
    /// A pane header button.
    PaneButton(PaneId, PaneButton),
    /// Split border `n` (index into `Layout::splitters`).
    Splitter(usize),
    /// The center with no panes.
    Center,
    /// The status bar.
    Status,
    /// Palette row `n` (index into the visible rows).
    PaletteItem(usize),
    /// The palette's query row / frame.
    PaletteBox,
    /// Outside the open palette (a click closes it).
    PaletteOutside,
    /// The sidebar filter's clear button.
    SidebarFilterClear,
    /// A dialog's frame.
    DialogBox,
    /// Dialog field `n`.
    DialogField(usize),
    /// Dialog pick-list entry `n` (index into the visible rows).
    DialogItem(usize),
    /// Dialog button `n`.
    DialogButton(usize),
    /// A context menu's frame.
    MenuBox,
    /// Context menu entry `n`.
    MenuItem(usize),
    /// Something in a chrome surface: help, settings, the key-binding viewer,
    /// the inbox, a toast, or a status-bar or masthead chip.
    Surface(crate::surfaces::SurfaceHit),
}

impl Hit {
    /// Whether pressing on it draws a pressed state (so a press repaints).
    /// Pane bodies and backgrounds do not: a click in a terminal must not
    /// recompose the chrome.
    pub fn has_press_feedback(self) -> bool {
        !matches!(
            self,
            Hit::None
                | Hit::Masthead
                | Hit::SidebarHeader
                | Hit::SidebarEmpty
                | Hit::Panel
                | Hit::TabBar
                | Hit::Pane(_)
                | Hit::PaneHeader(_)
                | Hit::Center
                | Hit::Status
                | Hit::PaletteBox
                | Hit::PaletteOutside
                | Hit::DialogBox
                | Hit::MenuBox
        )
    }

    /// Whether it belongs to a dialog or context menu (a layer over the page:
    /// hovering one repaints the layer, not the chrome under it).
    pub fn is_overlay(self) -> bool {
        matches!(
            self,
            Hit::DialogBox
                | Hit::DialogField(_)
                | Hit::DialogItem(_)
                | Hit::DialogButton(_)
                | Hit::MenuBox
                | Hit::MenuItem(_)
        )
    }
}

impl Hit {
    /// Whether resting the pointer on it shows a tooltip (icon-only buttons).
    pub fn has_tooltip(self) -> bool {
        matches!(
            self,
            Hit::MastSidebar
                | Hit::MastPanel
                | Hit::MastTerminal
                | Hit::MastTui
                | Hit::NewTab
                | Hit::TabClose(_)
                | Hit::SidebarPlus(_)
                | Hit::PaneButton(..)
                | Hit::Surface(crate::surfaces::SurfaceHit::AppKeys)
        )
    }
}

fn classify(p: Probe<'_>) -> Hit {
    match p {
        Probe::Hit(r) => r.hit,
        Probe::Outside => Hit::PaletteOutside,
        Probe::Miss => Hit::None,
    }
}

/// What is at `(x, y)` (physical px), with the layout it was resolved under.
pub fn probe(app: &App, x: f32, y: f32) -> (Hit, Layout) {
    let l = app.layout();
    let stamp = hit_stamp(app, &l);
    let shared = app.hit_map();
    let live = {
        let map = shared.lock();
        (map.stamp() == stamp && !map.is_empty()).then(|| classify(map.probe(x, y)))
    };
    let hit = live.unwrap_or_else(|| classify(View::dry_hit_map(app).probe(x, y)));
    (hit, l)
}

#[cfg(test)]
mod tests;
