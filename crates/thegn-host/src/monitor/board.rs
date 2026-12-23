//! Panel placement and navigation for a monitor tab.

use termwiz::surface::Surface;

use crate::{
    compositor::Rect,
    sections::{self, Section},
};
use thegn_metrics::collect::CollectorSet;

use super::layout::{self, Node, PanelId, PanelSpec, Placed, Solution, Variant, VariantKind};
use super::tabs::overview::{OverviewModel, OverviewView};
use crate::monitor_sampler::Demand;

/// The small surface a tab exposes to the board. `rows` describes its
/// scrollable content.
pub(super) trait TabView {
    fn specs(&self) -> &'static [PanelSpec];
    fn template(&self) -> Node;
    fn demand(&self, panel: PanelId) -> CollectorSet;
    fn paint(
        &self,
        surface: &mut Surface,
        placed: &Placed,
        rect: Rect,
        scroll: usize,
        sections: &[Section],
    );
}

/// The full-area section-stack view used by tabs without a board view: Processes,
/// Notifications, and GPU when no engine device is present. Its demand is
/// exactly the collectors `MonitorHistory::ingest_frame` reads, so history keeps
/// filling without a full collector sweep.
pub(super) struct SectionStackTab;

pub(super) enum ActiveView<'a> {
    SectionStack(SectionStackTab),
    Gpu(super::tabs::gpu::view::GpuView<'a>),
    Cpu(super::tabs::cpu::view::CpuView<'a>),
    Overview(OverviewView<'a>),
    Power(super::tabs::power::view::PowerView<'a>),
    Network(super::tabs::network::view::NetworkView<'a>),
    Memory(super::tabs::memory::view::MemoryView<'a>),
    Thermal(super::tabs::thermal::view::ThermalView<'a>),
    Disk(super::tabs::disk::view::DiskView<'a>),
    Containers(super::tabs::containers::view::ContainersView<'a>),
}

impl TabView for ActiveView<'_> {
    fn specs(&self) -> &'static [PanelSpec] {
        match self {
            Self::SectionStack(view) => view.specs(),
            Self::Gpu(view) => view.specs(),
            Self::Cpu(view) => view.specs(),
            Self::Overview(view) => view.specs(),
            Self::Power(view) => view.specs(),
            Self::Network(view) => view.specs(),
            Self::Memory(view) => view.specs(),
            Self::Thermal(view) => view.specs(),
            Self::Disk(view) => view.specs(),
            Self::Containers(view) => view.specs(),
        }
    }

    fn template(&self) -> Node {
        match self {
            Self::SectionStack(view) => view.template(),
            Self::Gpu(view) => view.template(),
            Self::Cpu(view) => view.template(),
            Self::Overview(view) => view.template(),
            Self::Power(view) => view.template(),
            Self::Network(view) => view.template(),
            Self::Memory(view) => view.template(),
            Self::Thermal(view) => view.template(),
            Self::Disk(view) => view.template(),
            Self::Containers(view) => view.template(),
        }
    }

    fn demand(&self, panel: PanelId) -> CollectorSet {
        match self {
            Self::SectionStack(view) => view.demand(panel),
            Self::Gpu(view) => view.demand(panel),
            Self::Cpu(view) => view.demand(panel),
            Self::Overview(view) => view.demand(panel),
            Self::Power(view) => view.demand(panel),
            Self::Network(view) => view.demand(panel),
            Self::Memory(view) => view.demand(panel),
            Self::Thermal(view) => view.demand(panel),
            Self::Disk(view) => view.demand(panel),
            Self::Containers(view) => view.demand(panel),
        }
    }

    fn paint(
        &self,
        surface: &mut Surface,
        placed: &Placed,
        rect: Rect,
        scroll: usize,
        sections: &[Section],
    ) {
        match self {
            Self::SectionStack(view) => view.paint(surface, placed, rect, scroll, sections),
            Self::Gpu(view) => view.paint(surface, placed, rect, scroll, sections),
            Self::Cpu(view) => view.paint(surface, placed, rect, scroll, sections),
            Self::Overview(view) => view.paint(surface, placed, rect, scroll, sections),
            Self::Power(view) => view.paint(surface, placed, rect, scroll, sections),
            Self::Network(view) => view.paint(surface, placed, rect, scroll, sections),
            Self::Memory(view) => view.paint(surface, placed, rect, scroll, sections),
            Self::Thermal(view) => view.paint(surface, placed, rect, scroll, sections),
            Self::Disk(view) => view.paint(surface, placed, rect, scroll, sections),
            Self::Containers(view) => view.paint(surface, placed, rect, scroll, sections),
        }
    }
}

impl<'a> ActiveView<'a> {
    pub(super) fn for_tab(tab: super::MonitorTab, model: &'a OverviewModel) -> Self {
        if tab == super::MonitorTab::Overview {
            ActiveView::Overview(OverviewView(model))
        } else {
            ActiveView::SectionStack(SectionStackTab)
        }
    }
}

const SECTION_STACK_PANEL: PanelId = PanelId("legacy");
const SECTION_STACK_VARIANTS: [Variant; 1] = [Variant {
    kind: VariantKind::Full,
    min: (1, 1),
    pref: (1, 1),
}];
const SECTION_STACK_SPECS: [PanelSpec; 1] = [PanelSpec {
    id: SECTION_STACK_PANEL,
    priority: 0,
    variants: &SECTION_STACK_VARIANTS,
}];

impl TabView for SectionStackTab {
    fn specs(&self) -> &'static [PanelSpec] {
        &SECTION_STACK_SPECS
    }

    fn template(&self) -> Node {
        Node::Panel(SECTION_STACK_PANEL)
    }

    fn demand(&self, _panel: PanelId) -> CollectorSet {
        let mut demand = CollectorSet::empty();
        for id in super::history::FRAME_COLLECTORS {
            demand.insert(id);
        }
        demand
    }

    fn paint(
        &self,
        surface: &mut Surface,
        placed: &Placed,
        rect: Rect,
        scroll: usize,
        sections: &[Section],
    ) {
        if placed.id == SECTION_STACK_PANEL {
            sections::render_stack(surface, rect, scroll, sections);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EscOutcome {
    Unzoomed,
    Close,
}

#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Board {
    focus: Option<PanelId>,
    zoom: Option<PanelId>,
}

impl Board {
    pub(super) fn solve(&self, view: &impl TabView, area: Rect) -> Solution {
        layout::solve(&view.template(), view.specs(), area, self.zoom, &[])
    }

    pub(super) fn placed(&self, view: &impl TabView, area: Rect) -> Vec<Placed> {
        self.solve(view, area).placed
    }

    pub(super) fn hidden_count(&self, view: &impl TabView, area: Rect) -> usize {
        self.solve(view, area).hidden()
    }

    pub(super) fn focus_next(&mut self, placed: &[Placed]) {
        self.move_focus(placed, 1);
    }

    pub(super) fn focus_prev(&mut self, placed: &[Placed]) {
        self.move_focus(placed, -1);
    }

    fn move_focus(&mut self, placed: &[Placed], delta: isize) {
        if self.zoom.is_some() {
            return;
        }
        if placed.len() < 2 {
            self.focus = None;
            return;
        }
        let current = placed.iter().position(|panel| Some(panel.id) == self.focus);
        let next = match current {
            Some(index) => (index as isize + delta).rem_euclid(placed.len() as isize) as usize,
            None if delta < 0 => placed.len() - 1,
            None => 0,
        };
        self.focus = Some(placed[next].id);
    }

    pub(super) fn toggle_zoom(&mut self, placed: &[Placed]) {
        if self.zoom.is_some() {
            self.zoom = None;
        } else if placed.len() < 2 {
            self.focus = None;
        } else if let Some(focus) = self
            .focus
            .filter(|focus| placed.iter().any(|panel| panel.id == *focus))
        {
            self.zoom = Some(focus);
        } else if let Some(panel) = placed.first() {
            self.focus = Some(panel.id);
            self.zoom = Some(panel.id);
        }
    }

    pub(super) fn is_zoomed(&self) -> bool {
        self.zoom.is_some()
    }

    pub(super) fn esc(&mut self) -> EscOutcome {
        if self.zoom.take().is_some() {
            EscOutcome::Unzoomed
        } else {
            EscOutcome::Close
        }
    }

    pub(super) fn demand(&self, view: &impl TabView, area: Rect, base_ms: u32) -> Demand {
        let collectors =
            self.solve(view, area)
                .placed
                .iter()
                .fold(CollectorSet::empty(), |mut set, panel| {
                    for id in view.demand(panel.id).iter() {
                        set.insert(id);
                    }
                    set
                });
        Demand {
            collectors,
            base_ms,
        }
    }

    pub(super) fn paint(
        &self,
        view: &impl TabView,
        surface: &mut Surface,
        area: Rect,
        scroll: usize,
        sections: &[Section],
    ) {
        for placed in self.solve(view, area).placed {
            let Some(rect) = intersect(placed.rect, area) else {
                continue;
            };
            let mut clipped = placed;
            clipped.rect = rect;
            view.paint(surface, &clipped, rect, scroll, sections);
        }
    }
}

fn intersect(rect: Rect, area: Rect) -> Option<Rect> {
    let x = rect.x.max(area.x);
    let y = rect.y.max(area.y);
    let right = rect
        .x
        .saturating_add(rect.cols)
        .min(area.x.saturating_add(area.cols));
    let bottom = rect
        .y
        .saturating_add(rect.rows)
        .min(area.y.saturating_add(area.rows));
    (right > x && bottom > y).then_some(Rect {
        x,
        y,
        cols: right - x,
        rows: bottom - y,
    })
}

/// Text for the tab-bar's right cluster, kept pure for a focused regression test.
pub(super) fn hidden_label(hidden: usize) -> Option<String> {
    (hidden > 0).then(|| format!("+{hidden} hidden"))
}

#[cfg(test)]
#[path = "board_tests.rs"]
mod tests;
