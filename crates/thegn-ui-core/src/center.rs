//! The center pane tree — what replaces zellij's swap layouts. Each tab owns a
//! `CenterTree`: tiled splits (row/column, weighted) and stacks (tabbed, one
//! visible). It serializes to JSON for `tab_layout.pane_tree` (resurrect) and
//! lays out to pane rects deterministically — no flexbox engine needed for the
//! tiling itself.
//!
// The split tree is foundation for the multi-pane center; it's exercised by
// tests and wired into the live render path as Phase 2 grows past one pane.
#![allow(dead_code)]

use serde::{Deserialize, Serialize};

use crate::geom::Rect;

/// Stable per-pane identifier within a tab.
pub type PaneId = u32;

/// Split axis: `Row` lays children left-to-right (divides columns); `Col` lays
/// them top-to-bottom (divides rows).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Dir {
    Row,
    Col,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum CenterTree {
    /// A single terminal pane filling its rect.
    Leaf(PaneId),
    /// Tiled children with per-child weights (the vertical/horizontal arrangements).
    Split { dir: Dir, children: Vec<Branch> },
    /// Stacked panes (zellij-style): only `active` is expanded; every other
    /// member collapses to a one-row title bar above or below it, in order
    /// (see [`CenterTree::stack_bars`]).
    Stack { panes: Vec<PaneId>, active: usize },
}

/// A tab's zoom level — the `Ctrl+Alt+z` cycle, remembered per tab so leaving a
/// worktree and coming back restores exactly the zoom (and pane) you left.
/// Deliberately not persisted: a restart comes back tiled.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Grow {
    /// The normal split layout.
    #[default]
    Tiled,
    /// The focused pane fills the center region; all chrome stays.
    Maximized,
    /// The focused pane takes the whole window (only the configured bars stay).
    Fullscreen,
}

/// The fewest rows a stack's expanded member keeps before its siblings'
/// collapsed title bars are dropped (frame ring + a couple of content rows).
pub const STACK_MIN_EXPANDED_ROWS: usize = 4;

/// Pane frames and collapsed bars from one geometry walk. Rendering and mouse
/// dispatch consume both, while pane-only callers need not allocate bar storage.
pub struct FramedLayout {
    pub frames: Vec<(PaneId, Rect, Rect)>,
    pub bars: Vec<(PaneId, Rect)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Branch {
    pub weight: f32,
    pub child: CenterTree,
}

impl CenterTree {
    /// A fresh single-pane tree.
    pub fn single(pane: PaneId) -> Self {
        CenterTree::Leaf(pane)
    }

    /// Lay the tree out within `rect`, yielding `(pane, rect)` for every visible
    /// pane (stack members other than `active` are omitted — they're collapsed
    /// to the title bars [`CenterTree::stack_bars`] yields).
    pub fn layout(&self, rect: Rect) -> Vec<(PaneId, Rect)> {
        let mut out = Vec::new();
        self.visit_layout(rect, &mut |p, r| out.push((p, r)), &mut |_, _| {});
        out
    }

    /// The one-row title bars of every collapsed stack member, `(pane, bar
    /// rect)`, laid out by the same pass as [`CenterTree::layout`] so the two
    /// always agree. Empty for a tree without stacks.
    pub fn stack_bars(&self, rect: Rect) -> Vec<(PaneId, Rect)> {
        let mut bars = Vec::new();
        self.visit_layout(rect, &mut |_, _| {}, &mut |p, r| bars.push((p, r)));
        bars
    }

    fn visit_layout(
        &self,
        rect: Rect,
        pane: &mut impl FnMut(PaneId, Rect),
        bar: &mut impl FnMut(PaneId, Rect),
    ) {
        match self {
            CenterTree::Leaf(p) => pane(*p, rect),
            CenterTree::Stack { panes, active } => {
                if panes.is_empty() {
                    return;
                }
                let a = if *active < panes.len() { *active } else { 0 };
                let collapsed = panes.len() - 1;
                // Too short to keep a usable expanded pane under the bars: the
                // active member fills the rect alone.
                if collapsed == 0
                    || rect.cols < 2
                    || rect.rows < collapsed + STACK_MIN_EXPANDED_ROWS
                {
                    pane(panes[a], rect);
                    return;
                }
                let bar_rect = |y: usize| Rect {
                    x: rect.x,
                    y,
                    cols: rect.cols,
                    rows: 1,
                };
                let bottom = rect.y + rect.rows;
                for (i, p) in panes.iter().enumerate() {
                    if i < a {
                        bar(*p, bar_rect(rect.y + i));
                    } else if i > a {
                        bar(*p, bar_rect(bottom - (panes.len() - i)));
                    }
                }
                pane(
                    panes[a],
                    Rect {
                        x: rect.x,
                        y: rect.y + a,
                        cols: rect.cols,
                        rows: rect.rows - collapsed,
                    },
                );
            }
            CenterTree::Split { dir, children } => {
                if children.is_empty() {
                    return;
                }
                let total: f32 = children.iter().map(|b| b.weight.max(0.0)).sum();
                // No positive weight at all (e.g. an imported layout with every
                // weight 0): split equally. Decided once, before `total` is
                // replaced, so the per-child weight below sees the same rule.
                let equal = total <= 0.0;
                let total = if equal { children.len() as f32 } else { total };
                let extent = match dir {
                    Dir::Row => rect.cols,
                    Dir::Col => rect.rows,
                };
                // Integer apportionment that sums exactly to `extent` (last child
                // absorbs the rounding remainder — no gaps, no overlap). Each
                // non-last child is clamped to the space still remaining so the
                // running offset can never exceed `extent`: with many tiny splits
                // the per-child `round()` can each round up, and an unclamped sum
                // would push later children past the rect boundary (and collapse
                // the last child to 0). Clamping keeps every child inside `rect`.
                let mut offset = 0usize;
                for (i, b) in children.iter().enumerate() {
                    let w = if equal { 1.0 } else { b.weight.max(0.0) };
                    let remaining = extent.saturating_sub(offset);
                    let size = if i + 1 == children.len() {
                        remaining
                    } else {
                        (((w / total) * extent as f32).round() as usize).min(remaining)
                    };
                    let child_rect = match dir {
                        Dir::Row => Rect {
                            x: rect.x + offset,
                            y: rect.y,
                            cols: size,
                            rows: rect.rows,
                        },
                        Dir::Col => Rect {
                            x: rect.x,
                            y: rect.y + offset,
                            cols: rect.cols,
                            rows: size,
                        },
                    };
                    b.child.visit_layout(child_rect, pane, bar);
                    offset += size;
                }
            }
        }
    }

    /// Every pane id in the tree (visible or not) — for spawn/teardown bookkeeping.
    pub fn pane_ids(&self) -> Vec<PaneId> {
        let mut v = Vec::new();
        self.collect_ids(&mut v);
        v
    }

    fn collect_ids(&self, v: &mut Vec<PaneId>) {
        match self {
            CenterTree::Leaf(p) => v.push(*p),
            CenterTree::Stack { panes, .. } => v.extend_from_slice(panes),
            CenterTree::Split { children, .. } => {
                for b in children {
                    b.child.collect_ids(v);
                }
            }
        }
    }

    /// Expand `pane` in whichever stack holds it (a click on its collapsed
    /// title bar). Returns whether `pane` is a stack member at all.
    pub fn activate_stack_member(&mut self, pane: PaneId) -> bool {
        match self {
            CenterTree::Leaf(_) => false,
            CenterTree::Stack { panes, active } => match panes.iter().position(|p| *p == pane) {
                Some(i) => {
                    *active = i;
                    true
                }
                None => false,
            },
            CenterTree::Split { children, .. } => children
                .iter_mut()
                .any(|b| b.child.activate_stack_member(pane)),
        }
    }

    /// Rewrite every leaf id through `f` (used to remap a resurrected tree's
    /// stale pane ids onto freshly-spawned panes).
    pub fn remap(&mut self, f: &mut impl FnMut(PaneId) -> PaneId) {
        match self {
            CenterTree::Leaf(p) => *p = f(*p),
            CenterTree::Stack { panes, .. } => {
                for p in panes {
                    *p = f(*p);
                }
            }
            CenterTree::Split { children, .. } => {
                for b in children {
                    b.child.remap(f);
                }
            }
        }
    }

    /// Split the leaf `target` along `dir`, adding `new_id` beside it (equal
    /// weights). Returns whether the target was found.
    pub fn split(&mut self, target: PaneId, dir: Dir, new_id: PaneId) -> bool {
        match self {
            CenterTree::Leaf(p) if *p == target => {
                let old = *p;
                *self = CenterTree::Split {
                    dir,
                    children: vec![
                        Branch {
                            weight: 1.0,
                            child: CenterTree::Leaf(old),
                        },
                        Branch {
                            weight: 1.0,
                            child: CenterTree::Leaf(new_id),
                        },
                    ],
                };
                true
            }
            CenterTree::Leaf(_) | CenterTree::Stack { .. } => false,
            CenterTree::Split { children, .. } => children
                .iter_mut()
                .any(|b| b.child.split(target, dir, new_id)),
        }
    }

    /// Adopt `new_id` (a pane moved in from another tab) beside `target`: a
    /// normal split when `target` is a plain leaf, otherwise (the target sits in
    /// a stack, or is absent) the whole tree is wrapped in a root row split so
    /// the adopted pane is never lost.
    pub fn adopt_beside(&mut self, target: PaneId, new_id: PaneId) -> bool {
        if self.split(target, Dir::Row, new_id) {
            return true;
        }
        let old = std::mem::replace(self, CenterTree::Leaf(new_id));
        *self = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: old,
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(new_id),
                },
            ],
        };
        true
    }

    /// Remove `target` from the tree, collapsing a now-single-child split into
    /// that child. A nested stack emptied by the removal is dropped from its
    /// parent split. Returns `true` if removed. Returns `false` (tree untouched)
    /// when `target` is absent or is the root-level last pane (`Leaf(target)` or
    /// a root `Stack` holding only `target`, or a deserialized root split whose
    /// only pane is `target`); the caller closes the tab instead.
    pub fn remove(&mut self, target: PaneId) -> bool {
        match self {
            CenterTree::Leaf(_) => false,
            CenterTree::Stack { panes, active } => {
                if let Some(i) = panes.iter().position(|p| *p == target) {
                    if panes.len() == 1 {
                        // Would empty the stack: the parent split (if any) drops it.
                        return false;
                    }
                    panes.remove(i);
                    // Keep the same member expanded when an earlier one leaves:
                    // its index shifts down by one with the removal.
                    if i < *active {
                        *active -= 1;
                    }
                    if *active >= panes.len() {
                        *active = panes.len().saturating_sub(1);
                    }
                    true
                } else {
                    false
                }
                let Some(i) = panes.iter().position(|p| *p == target) else {
                    return false;
                };
                panes.remove(i);
                if i < *active {
                    *active -= 1;
                }
                *active = (*active).min(panes.len() - 1);
                true
            }
            CenterTree::Split { children, .. } => {
                // Direct child whose only pane is `target`: a leaf, a nested
                // stack holding only `target`, or a degenerate (deserialized)
                // split that reduces to it.
                if let Some(i) = children.iter().position(|b| b.child.holds_only(target)) {
                    if children
                        .iter()
                        .enumerate()
                        .all(|(j, b)| j == i || b.child.pane_ids().is_empty())
                    {
                        // `target` is this split's only pane — a one-child (or
                        // empty-sibling) split, only reachable from a persisted
                        // or imported tree. Removing it would leave a pane-less
                        // tab: refuse, like a root `Leaf`; a parent split drops
                        // this whole subtree instead.
                        return false;
                    }
                    children.remove(i);
                    if children.len() == 1
                        && let Some(only) = children.pop()
                    {
                        *self = only.child;
                    }
                    return true;
                }
                // Otherwise recurse into nested splits/stacks.
                children.iter_mut().any(|b| b.child.remove(target))
            }
        }
    }

    /// Whether `target` is the one and only pane in this subtree.
    fn holds_only(&self, target: PaneId) -> bool {
        fn visit(tree: &CenterTree, target: PaneId, found: &mut bool) -> bool {
            match tree {
                CenterTree::Leaf(p) => {
                    if *p != target || *found {
                        return false;
                    }
                    *found = true;
                    true
                }
                CenterTree::Stack { panes, .. } => {
                    for pane in panes {
                        if *pane != target || *found {
                            return false;
                        }
                        *found = true;
                    }
                    true
                }
                CenterTree::Split { children, .. } => children
                    .iter()
                    .all(|branch| visit(&branch.child, target, found)),
            }
        }

        let mut found = false;
        visit(self, target, &mut found) && found
    }

    /// Rotate the innermost split containing `target`'s leaf slot. A row
    /// becomes a column without changing child order; a column becomes a row
    /// with child order reversed. The inverse direction applies the inverse
    /// cycle. Branch weights travel with their children.
    pub fn rotate(&mut self, target: PaneId, clockwise: bool) -> bool {
        match self {
            CenterTree::Leaf(_) => false,
            // A stack member has no independent geometric slot to rotate.
            CenterTree::Stack { .. } => false,
            CenterTree::Split { dir, children } => {
                if children
                    .iter()
                    .any(|branch| matches!(&branch.child, CenterTree::Leaf(id) if *id == target))
                {
                    // Clockwise: row → column keeps order, column → row
                    // reverses it. Anticlockwise is the exact inverse.
                    let reverse = matches!((*dir, clockwise), (Dir::Col, true) | (Dir::Row, false));
                    *dir = match *dir {
                        Dir::Row => Dir::Col,
                        Dir::Col => Dir::Row,
                    };
                    if reverse {
                        children.reverse();
                    }
                    true
                } else {
                    children
                        .iter_mut()
                        .any(|branch| branch.child.rotate(target, clockwise))
                }
            }
        }
    }
}

/// Horizontal padding (cells) between a pane's frame ring and its content,
/// each side — `[theme] pane_padding`. A process-global because the framed
/// layout is computed from pure render paths everywhere; the loop stores it
/// at startup and on config reload.
pub static PANE_HPAD: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Inset a rect by the pane's frame ring (1 cell) plus the configured
/// horizontal padding. Degenerate rects collapse toward zero.
pub fn inset(r: Rect) -> Rect {
    let pad = PANE_HPAD.load(std::sync::atomic::Ordering::Relaxed);
    inset_with_padding(r, pad)
}

fn inset_with_padding(r: Rect, pad: usize) -> Rect {
    let right = r.x.saturating_add(r.cols);
    let bottom = r.y.saturating_add(r.rows);
    let x = r.x.saturating_add(1).saturating_add(pad).min(right);
    let y = r.y.saturating_add(1).min(bottom);
    Rect {
        x,
        y,
        cols: right
            .saturating_sub(x)
            .saturating_sub(1)
            .saturating_sub(pad),
        rows: bottom.saturating_sub(y).saturating_sub(1),
    }
}

impl CenterTree {
    /// Like [`CenterTree::layout`], but every pane reserves a 1-cell frame ring:
    /// yields `(pane, frame rect, content rect)`. The frame is where
    /// `borders::draw_pane_frames` paints; the content rect is what the PTY and
    /// emulator surface get.
    pub fn layout_framed(&self, rect: Rect) -> Vec<(PaneId, Rect, Rect)> {
        let mut frames = Vec::new();
        self.visit_layout(
            rect,
            &mut |p, r| frames.push((p, r, inset(r))),
            &mut |_, _| {},
        );
        frames
    }

    /// Both kinds of displayed geometry in one pass, with no discarded vectors.
    pub fn layout_framed_with_bars(&self, rect: Rect) -> FramedLayout {
        let mut frames = Vec::new();
        let mut bars = Vec::new();
        self.visit_layout(
            rect,
            &mut |p, r| frames.push((p, r, inset(r))),
            &mut |p, r| bars.push((p, r)),
        );
        FramedLayout { frames, bars }
    }
}

/// A focus-move direction. Reused by the resize/swap geometry ops so "the pane
/// to the left" means the same thing to focus, resize and swap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Move {
    Left,
    Right,
    Up,
    Down,
}

impl Move {
    /// The split axis this direction operates on: `Left`/`Right` shift a row
    /// split's columns, `Up`/`Down` a column split's rows.
    fn axis(self) -> Dir {
        match self {
            Move::Left | Move::Right => Dir::Row,
            Move::Up | Move::Down => Dir::Col,
        }
    }

    /// Whether the dir-side neighbour sits at the *higher* child index
    /// (`Right`/`Down`) rather than the lower (`Left`/`Up`).
    fn toward_high(self) -> bool {
        matches!(self, Move::Right | Move::Down)
    }
}

/// A side of a pane — the target edge for a drag-to-rearrange re-anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Side {
    Left,
    Right,
    Top,
    Bottom,
}

/// Fraction of an adjacent pair's combined weight moved per keyboard resize
/// step. Small enough to feel like a nudge, large enough to be visible.
pub const RESIZE_STEP: f32 = 0.06;

/// Each of an adjacent pair keeps at least this fraction of their combined
/// weight — the clamp that makes "a pane can never be resized to zero" true at
/// the weight level (integer cell apportionment bounds the rest).
pub const MIN_SHARE: f32 = 0.10;

/// Outcome of [`CenterTree::resize`] — the caller repaints + persists on
/// `Resized`, shows a hint on `NoTarget`, and does nothing on `AtLimit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeOutcome {
    /// Weights changed; persist the new layout and repaint.
    Resized,
    /// A matching border was found but the neighbour is already at the minimum
    /// share — a harmless no-op (repeated presses stop here).
    AtLimit,
    /// No matching-axis ancestor with a neighbour on that side — a harmless
    /// no-op with a statusbar hint.
    NoTarget,
}

/// Internal result of the recursive resize walk.
enum WalkResize {
    /// The target was not in this subtree.
    NotFound,
    /// The target is in this subtree but no resize happened here — bubble up so
    /// an ancestor split on the matching axis can host it.
    Contains,
    /// The resize was performed (or found its border and hit the clamp).
    Done { changed: bool },
}

impl CenterTree {
    /// Grow the focused pane by one `step` toward `mv`, shrinking the neighbour
    /// on that side. Operates at the nearest ancestor split whose axis matches
    /// `mv` and which has a neighbour on the `mv` side of the branch containing
    /// `target`; weight only ever moves between that adjacent pair, so the rest
    /// of the split (and the whole-tree total) is undisturbed. Clamped so the
    /// neighbour never drops below [`MIN_SHARE`].
    pub fn resize(&mut self, target: PaneId, mv: Move, step: f32) -> ResizeOutcome {
        match self.resize_walk(target, mv.axis(), mv.toward_high(), step) {
            WalkResize::Done { changed: true } => ResizeOutcome::Resized,
            WalkResize::Done { changed: false } => ResizeOutcome::AtLimit,
            WalkResize::NotFound | WalkResize::Contains => ResizeOutcome::NoTarget,
        }
    }

    fn resize_walk(
        &mut self,
        target: PaneId,
        axis: Dir,
        toward_high: bool,
        step: f32,
    ) -> WalkResize {
        match self {
            CenterTree::Leaf(p) => {
                if *p == target {
                    WalkResize::Contains
                } else {
                    WalkResize::NotFound
                }
            }
            // A stack is a positional unit: if the target is any member, the
            // resize happens at the stack's parent split.
            CenterTree::Stack { panes, .. } => {
                if panes.contains(&target) {
                    WalkResize::Contains
                } else {
                    WalkResize::NotFound
                }
            }
            CenterTree::Split { dir, children } => {
                let dir = *dir;
                for i in 0..children.len() {
                    match children[i]
                        .child
                        .resize_walk(target, axis, toward_high, step)
                    {
                        WalkResize::Done { changed } => return WalkResize::Done { changed },
                        WalkResize::NotFound => continue,
                        WalkResize::Contains => {
                            if dir == axis {
                                let neighbour = if toward_high {
                                    (i + 1 < children.len()).then_some(i + 1)
                                } else {
                                    // `checked_sub`, not `(i >= 1).then_some(i - 1)`:
                                    // `then_some` evaluates its argument eagerly, so
                                    // the leftmost/topmost child (`i == 0`) underflowed
                                    // instead of reporting "no neighbour on this side".
                                    i.checked_sub(1)
                                };
                                if let Some(j) = neighbour {
                                    // A restored pane_tree row split with two
                                    // zero-weight leaves can render 50/50 in 100
                                    // columns (named layouts replace nonpositive
                                    // weights on import). Seed equal weights before
                                    // the first resize reaches that split.
                                    if children.iter().all(|branch| branch.weight.max(0.0) == 0.0) {
                                        for branch in children.iter_mut() {
                                            branch.weight = 1.0;
                                        }
                                    }
                                    let changed = shift_pair(children, i, j, step);
                                    return WalkResize::Done { changed };
                                }
                            }
                            // Wrong axis, or no neighbour on this side here:
                            // bubble up so a higher matching-axis ancestor tries.
                            return WalkResize::Contains;
                        }
                    }
                }
                WalkResize::NotFound
            }
        }
    }

    /// Exchange the positional slots of panes `a` and `b`, keeping each slot's
    /// weight (so a small pane swapped into a big slot becomes big — tmux
    /// `swap-pane` semantics). When a pane is a stack member the *whole stack*
    /// is the unit that moves (stacks are a positional unit). Two members of
    /// one stack have no slot to exchange: they trade places inside the stack,
    /// and the stack keeps the same *pane* expanded. Returns whether anything
    /// moved (both panes must exist and differ).
    ///
    /// Total: it works on index paths and split borrows, never unwraps, and
    /// returns `false` without touching the tree for any input — duplicate
    /// leaves, a missing pane, the reserved sentinel id.
    pub fn swap(&mut self, a: PaneId, b: PaneId) -> bool {
        if a == b {
            return false;
        }
        let (Some(pa), Some(pb)) = (self.positional_path(a), self.positional_path(b)) else {
            return false;
        };
        if pa == pb {
            return self.swap_within_stack(&pa, a, b);
        }
        if pa.starts_with(&pb) || pb.starts_with(&pa) {
            return false;
        }
        self.swap_nodes(&pa, &pb)
    }

    /// A pane-less temporary node (an empty split) used while moving subtrees.
    fn placeholder() -> CenterTree {
        CenterTree::Split {
            dir: Dir::Row,
            children: Vec::new(),
        }
    }

    /// Re-anchor `dragged` as a new split on `side` of `target` (the
    /// drag-to-edge rearrange). `dragged` is removed from its current slot, then
    /// `target`'s slot becomes a two-child split with `dragged` on `side`.
    /// Weights renormalize to equal. Returns whether it happened (both must
    /// exist and differ, and `dragged` must be removable — never the sole pane);
    /// a `false` return leaves the tree untouched.
    pub fn anchor(&mut self, dragged: PaneId, target: PaneId, side: Side) -> bool {
        if dragged == target
            || self.positional_path(dragged).is_none()
            || self.positional_path(target).is_none()
        {
            return false;
        }
        let mut next = self.clone();
        // Lift the dragged pane out of its slot (collapsing single-child splits).
        if !next.remove(dragged) {
            return false; // it was the sole pane — nothing to re-anchor onto
        }
        // Re-find the target (removal may have collapsed its parent) and wrap it.
        let Some(node) = next
            .positional_path(target)
            .and_then(|p| next.node_at_mut(&p))
        else {
            return false;
        };
        let (dir, dragged_first) = match side {
            Side::Left => (Dir::Row, true),
            Side::Right => (Dir::Row, false),
            Side::Top => (Dir::Col, true),
            Side::Bottom => (Dir::Col, false),
        };
        // A pane-less placeholder, overwritten through the same borrow below
        // (never looked up by id, so no pane id is reserved as a sentinel).
        let target_sub = std::mem::replace(node, CenterTree::placeholder());
        let dragged_leaf = CenterTree::Leaf(dragged);
        let (a, b) = if dragged_first {
            (dragged_leaf, target_sub)
        } else {
            (target_sub, dragged_leaf)
        };
        *node = CenterTree::Split {
            dir,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: a,
                },
                Branch {
                    weight: 1.0,
                    child: b,
                },
            ],
        };
        *self = next;
        true
    }

    /// Child-index path to the positional node whose *visible representative*
    /// is `p`: the `Leaf` node for a tiled pane, or the enclosing `Stack` for a
    /// stacked member. That node is the unit [`CenterTree::swap`] moves.
    fn positional_path(&self, p: PaneId) -> Option<Vec<usize>> {
        match self {
            CenterTree::Leaf(id) => (*id == p).then(Vec::new),
            CenterTree::Stack { panes, .. } => panes.contains(&p).then(Vec::new),
            CenterTree::Split { children, .. } => children.iter().enumerate().find_map(|(i, b)| {
                b.child.positional_path(p).map(|mut rest| {
                    rest.insert(0, i);
                    rest
                })
            }),
        }
    }

    /// The node at `path`, if the path is valid.
    fn node_at_mut(&mut self, path: &[usize]) -> Option<&mut CenterTree> {
        let Some((&i, rest)) = path.split_first() else {
            return Some(self);
        };
        match self {
            CenterTree::Split { children, .. } => children.get_mut(i)?.child.node_at_mut(rest),
            CenterTree::Leaf(_) | CenterTree::Stack { .. } => None,
        }
    }

    /// Trade two members of the stack at `path`, keeping the same pane expanded.
    fn swap_within_stack(&mut self, path: &[usize], a: PaneId, b: PaneId) -> bool {
        let Some(CenterTree::Stack { panes, active }) = self.node_at_mut(path) else {
            return false;
        };
        let (Some(ia), Some(ib)) = (
            panes.iter().position(|p| *p == a),
            panes.iter().position(|p| *p == b),
        ) else {
            return false;
        };
        panes.swap(ia, ib);
        if *active == ia {
            *active = ib;
        } else if *active == ib {
            *active = ia;
        }
        true
    }

    /// Exchange the nodes at two disjoint, non-nested paths, via split borrows
    /// at their lowest common ancestor.
    fn swap_nodes(&mut self, pa: &[usize], pb: &[usize]) -> bool {
        let (Some((&ia, ra)), Some((&ib, rb))) = (pa.split_first(), pb.split_first()) else {
            return false;
        };
        let CenterTree::Split { children, .. } = self else {
            return false;
        };
        if ia == ib {
            return children
                .get_mut(ia)
                .is_some_and(|branch| branch.child.swap_nodes(ra, rb));
        }
        let ((lo, rlo), (hi, rhi)) = if ia < ib {
            ((ia, ra), (ib, rb))
        } else {
            ((ib, rb), (ia, ra))
        };
        let (left, right) = children.split_at_mut(hi);
        let (Some(lo_branch), Some(hi_branch)) = (left.get_mut(lo), right.first_mut()) else {
            return false;
        };
        let (Some(x), Some(y)) = (
            lo_branch.child.node_at_mut(rlo),
            hi_branch.child.node_at_mut(rhi),
        ) else {
            return false;
        };
        std::mem::swap(x, y);
        true
    }
}

/// Move `step` fraction of the combined weight of an adjacent pair from
/// `shrink` into `grow`, clamped so `shrink` keeps at least [`MIN_SHARE`] of the
/// pair. The pair's sum is conserved, so siblings and the whole-tree total are
/// untouched. Returns whether any weight actually moved.
fn shift_pair(children: &mut [Branch], grow: usize, shrink: usize, step: f32) -> bool {
    let a = children[grow].weight.max(0.0);
    let b = children[shrink].weight.max(0.0);
    let pair = a + b;
    if pair <= 0.0 {
        return false;
    }
    let min = MIN_SHARE * pair;
    // Never pull `shrink` below the minimum share; never negative.
    let delta = (step * pair).min(b - min).max(0.0);
    if delta <= f32::EPSILON {
        return false;
    }
    children[grow].weight = a + delta;
    children[shrink].weight = b - delta;
    true
}

/// Pick the pane to focus when moving `dir` from `from`, given a computed
/// layout. Chooses the nearest pane whose center lies in that direction
/// (primary-axis distance, with a half-weight cross-axis penalty for alignment).
/// Pure → unit-tested without a terminal.
pub fn neighbor(layout: &[(PaneId, Rect)], from: PaneId, dir: Move) -> Option<PaneId> {
    let cur = layout.iter().find(|(id, _)| *id == from)?.1;
    let cx = cur.x as i64 + cur.cols as i64 / 2;
    let cy = cur.y as i64 + cur.rows as i64 / 2;
    layout
        .iter()
        .filter(|(id, _)| *id != from)
        .filter_map(|(id, r)| {
            let rx = r.x as i64 + r.cols as i64 / 2;
            let ry = r.y as i64 + r.rows as i64 / 2;
            let in_dir = match dir {
                Move::Left => rx < cx,
                Move::Right => rx > cx,
                Move::Up => ry < cy,
                Move::Down => ry > cy,
            };
            if !in_dir {
                return None;
            }
            let dist = match dir {
                Move::Left | Move::Right => (rx - cx).abs() + (ry - cy).abs() / 2,
                Move::Up | Move::Down => (ry - cy).abs() + (rx - cx).abs() / 2,
            };
            Some((*id, dist))
        })
        .min_by_key(|(_, d)| *d)
        .map(|(id, _)| id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full() -> Rect {
        Rect {
            x: 0,
            y: 0,
            cols: 100,
            rows: 40,
        }
    }

    fn pair(dir: Dir, ids: [PaneId; 2], weights: [f32; 2]) -> CenterTree {
        CenterTree::Split {
            dir,
            children: ids
                .into_iter()
                .zip(weights)
                .map(|(id, weight)| Branch {
                    weight,
                    child: CenterTree::Leaf(id),
                })
                .collect(),
        }
    }

    fn split_state(tree: &CenterTree) -> (Dir, Vec<(PaneId, f32)>) {
        let CenterTree::Split { dir, children } = tree else {
            panic!("expected split")
        };
        let slots = children
            .iter()
            .map(|branch| {
                let CenterTree::Leaf(id) = &branch.child else {
                    panic!("expected leaf")
                };
                (*id, branch.weight)
            })
            .collect();
        (*dir, slots)
    }

    #[test]
    fn rotate_clockwise_cycles_four_arrangements_and_counterclockwise_reverses_it() {
        let mut tree = pair(Dir::Row, [1, 2], [0.7, 0.3]);
        let clockwise = [
            (Dir::Row, vec![(1, 0.7), (2, 0.3)]),
            (Dir::Col, vec![(1, 0.7), (2, 0.3)]),
            (Dir::Row, vec![(2, 0.3), (1, 0.7)]),
            (Dir::Col, vec![(2, 0.3), (1, 0.7)]),
            (Dir::Row, vec![(1, 0.7), (2, 0.3)]),
        ];
        for expected in clockwise.iter().skip(1) {
            assert!(tree.rotate(1, true));
            assert_eq!(split_state(&tree), *expected);
        }
        for expected in clockwise.iter().rev().skip(1) {
            assert!(tree.rotate(1, false));
            assert_eq!(split_state(&tree), *expected);
        }
    }

    #[test]
    fn rotate_directions_are_inverses() {
        for dir in [Dir::Row, Dir::Col] {
            for ids in [[1, 2], [2, 1]] {
                let original = pair(dir, ids, [0.35, 0.65]);
                let mut rotated = original.clone();
                assert!(rotated.rotate(ids[0], true));
                assert!(rotated.rotate(ids[0], false));
                assert_eq!(rotated, original);
                let mut rotated = original.clone();
                assert!(rotated.rotate(ids[0], false));
                assert!(rotated.rotate(ids[0], true));
                assert_eq!(rotated, original);
            }
        }
    }

    #[test]
    fn rotate_only_touches_the_innermost_split_containing_target() {
        let mut tree = CenterTree::Split {
            dir: Dir::Col,
            children: vec![
                Branch {
                    weight: 0.4,
                    child: pair(Dir::Row, [1, 2], [0.25, 0.75]),
                },
                Branch {
                    weight: 0.6,
                    child: CenterTree::Leaf(3),
                },
            ],
        };
        assert!(tree.rotate(2, true));
        let CenterTree::Split { dir, children } = tree else {
            panic!("expected outer split")
        };
        assert_eq!(dir, Dir::Col);
        assert_eq!(children[0].weight, 0.4);
        assert_eq!(children[1].child, CenterTree::Leaf(3));
        assert_eq!(
            split_state(&children[0].child),
            (Dir::Col, vec![(1, 0.25), (2, 0.75)])
        );
    }

    #[test]
    fn rotate_preserves_weights_when_col_to_row_reverses_children() {
        let mut tree = pair(Dir::Col, [1, 2], [0.2, 0.8]);
        assert!(tree.rotate(2, true));
        assert_eq!(split_state(&tree), (Dir::Row, vec![(2, 0.8), (1, 0.2)]));
    }

    #[test]
    fn rotate_is_a_noop_for_lone_leaf_stack_member_or_missing_pane() {
        let mut leaf = CenterTree::single(1);
        assert!(!leaf.rotate(1, true));
        assert_eq!(leaf, CenterTree::Leaf(1));

        let mut root_stack = CenterTree::Stack {
            panes: vec![1, 2],
            active: 0,
        };
        assert!(!root_stack.rotate(1, true));
        assert_eq!(
            root_stack,
            CenterTree::Stack {
                panes: vec![1, 2],
                active: 0
            }
        );

        let mut stack = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 0.4,
                    child: CenterTree::Stack {
                        panes: vec![1, 2],
                        active: 0,
                    },
                },
                Branch {
                    weight: 0.6,
                    child: CenterTree::Leaf(3),
                },
            ],
        };
        let original = stack.clone();
        assert!(!stack.rotate(2, true));
        assert_eq!(stack, original);

        let mut missing = pair(Dir::Row, [1, 2], [0.4, 0.6]);
        let original = missing.clone();
        assert!(!missing.rotate(99, false));
        assert_eq!(missing, original);
    }

    #[test]
    fn leaf_fills_the_rect() {
        let t = CenterTree::single(7);
        assert_eq!(t.layout(full()), vec![(7, full())]);
    }

    #[test]
    fn even_row_split_partitions_columns_without_gaps() {
        let t = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(1),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(2),
                },
            ],
        };
        let l = t.layout(full());
        assert_eq!(
            l[0],
            (
                1,
                Rect {
                    x: 0,
                    y: 0,
                    cols: 50,
                    rows: 40
                }
            )
        );
        assert_eq!(
            l[1],
            (
                2,
                Rect {
                    x: 50,
                    y: 0,
                    cols: 50,
                    rows: 40
                }
            )
        );
        // No gaps / overlap: columns sum to the full width.
        assert_eq!(l[0].1.cols + l[1].1.cols, 100);
    }

    #[test]
    fn weighted_col_split_apportions_rows_and_absorbs_remainder() {
        let t = CenterTree::Split {
            dir: Dir::Col,
            children: vec![
                Branch {
                    weight: 2.0,
                    child: CenterTree::Leaf(1),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(2),
                },
            ],
        };
        let l = t.layout(full());
        // 2:1 of 40 rows -> 27 (rounded) + remainder 13.
        assert_eq!(l[0].1.rows + l[1].1.rows, 40);
        assert!(l[0].1.rows > l[1].1.rows);
        assert_eq!(l[1].1.y, l[0].1.rows); // second starts where first ends
    }

    #[test]
    fn many_tiny_splits_stay_within_the_rect() {
        // Regression: with more children than the extent has cells, each
        // non-last child's `round()` can push the running offset past `extent`,
        // drawing children outside the parent rect (and collapsing the last to
        // 0). Clamping each child to the remaining space must keep every rect
        // inside the parent and the offsets monotonic and bounded.
        let parent = Rect {
            x: 0,
            y: 0,
            cols: 10,
            rows: 3,
        };
        let children: Vec<Branch> = (0..6)
            .map(|i| Branch {
                weight: 1.0,
                child: CenterTree::Leaf(i as PaneId),
            })
            .collect();
        let t = CenterTree::Split {
            dir: Dir::Col,
            children,
        };
        let l = t.layout(parent);
        for (_, r) in &l {
            assert!(r.y >= parent.y, "child starts before the rect: {r:?}");
            assert!(
                r.y + r.rows <= parent.y + parent.rows,
                "child extends past the rect boundary: {r:?}"
            );
            assert!(
                r.x + r.cols <= parent.x + parent.cols,
                "child extends past the rect width: {r:?}"
            );
        }
        // Offsets never regress and the visible children exactly tile the extent.
        let mut expected_y = parent.y;
        for (_, r) in &l {
            assert_eq!(r.y, expected_y, "gap or overlap between children: {r:?}");
            expected_y += r.rows;
        }
        assert_eq!(expected_y, parent.y + parent.rows);
    }

    #[test]
    fn padded_collapsed_pane_content_stays_inside_its_frame() {
        let tree = pair(Dir::Row, [1, 2], [9.0, 1.0]);
        let parent = Rect {
            x: 0,
            y: 0,
            cols: 20,
            rows: 8,
        };

        let frames = tree.layout(parent);
        assert_eq!(
            frames[1].1,
            Rect {
                x: 18,
                y: 0,
                cols: 2,
                rows: 8
            }
        );
        let content = inset_with_padding(frames[1].1, 2);
        assert_eq!(content.x, 20);
        assert_eq!(content.cols, 0);
        assert!(content.x <= parent.x + parent.cols);
        assert!(content.x + content.cols <= parent.x + parent.cols);
    }

    #[test]
    fn stack_expands_the_active_pane_between_collapsed_bars() {
        let t = CenterTree::Stack {
            panes: vec![10, 11, 12],
            active: 1,
        };
        // Only the active member is a laid-out pane; the two others each give
        // up one row to a title bar (10 above, 12 below).
        let l = t.layout(full());
        assert_eq!(
            l,
            vec![(
                11,
                Rect {
                    x: 0,
                    y: 1,
                    cols: 100,
                    rows: 38
                }
            )]
        );
        let bar = |y| Rect {
            x: 0,
            y,
            cols: 100,
            rows: 1,
        };
        assert_eq!(t.stack_bars(full()), vec![(10, bar(0)), (12, bar(39))]);
        assert_eq!(t.pane_ids(), vec![10, 11, 12]);
    }

    #[test]
    fn stack_bars_and_expanded_pane_tile_the_rect_exactly() {
        // Every active position: bars + expanded pane cover the rect's rows
        // once each — no gap, no overlap.
        for active in 0..4 {
            let t = CenterTree::Stack {
                panes: vec![1, 2, 3, 4],
                active,
            };
            let mut rows: Vec<(usize, usize)> = t
                .layout(full())
                .into_iter()
                .chain(t.stack_bars(full()))
                .map(|(_, r)| (r.y, r.rows))
                .collect();
            rows.sort();
            let mut y = 0;
            for (ry, rr) in rows {
                assert_eq!(ry, y, "gap/overlap at active {active}");
                y += rr;
            }
            assert_eq!(y, 40);
            // Bars before the active member sit above it, the rest below.
            let pane = t.layout(full())[0].1;
            for (id, b) in t.stack_bars(full()) {
                let idx = [1, 2, 3, 4].iter().position(|p| *p == id).unwrap();
                assert_eq!(idx < active, b.y < pane.y, "bar {id} side");
            }
        }
    }

    #[test]
    fn stack_drops_bars_when_too_short_and_for_a_single_member() {
        let short = Rect {
            x: 0,
            y: 0,
            cols: 50,
            rows: 2 + STACK_MIN_EXPANDED_ROWS - 1,
        };
        let t = CenterTree::Stack {
            panes: vec![1, 2, 3],
            active: 2,
        };
        assert_eq!(t.layout(short), vec![(3, short)]);
        assert!(t.stack_bars(short).is_empty());
        // Exactly enough rows: the bars come back.
        let fits = Rect {
            rows: 2 + STACK_MIN_EXPANDED_ROWS,
            ..short
        };
        assert_eq!(t.stack_bars(fits).len(), 2);
        // A one-member stack is just its pane.
        let one = CenterTree::Stack {
            panes: vec![9],
            active: 0,
        };
        assert_eq!(one.layout(full()), vec![(9, full())]);
        assert!(one.stack_bars(full()).is_empty());
        // An out-of-range active index falls back to the first member.
        let stale = CenterTree::Stack {
            panes: vec![5, 6],
            active: 7,
        };
        assert_eq!(stale.layout(full())[0].0, 5);
    }

    #[test]
    fn stack_bars_follow_a_stack_nested_in_a_split() {
        // Row[ Leaf(1), Stack{[2,3], active 1} ] — the bar lives in the right column.
        let t = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(1),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Stack {
                        panes: vec![2, 3],
                        active: 1,
                    },
                },
            ],
        };
        assert_eq!(
            t.stack_bars(full()),
            vec![(
                2,
                Rect {
                    x: 50,
                    y: 0,
                    cols: 50,
                    rows: 1
                }
            )]
        );
        let l = t.layout(full());
        assert_eq!(l.len(), 2);
        assert_eq!(l[1].0, 3);
        assert_eq!(l[1].1.y, 1);
    }

    #[test]
    fn stack_omits_unpaintable_narrow_bars() {
        let t = CenterTree::Stack {
            panes: vec![1, 2],
            active: 1,
        };
        for cols in 0..=1 {
            let area = Rect { cols, ..full() };
            assert_eq!(t.layout(area), vec![(2, area)]);
            assert!(t.stack_bars(area).is_empty());
            let paired = t.layout_framed_with_bars(area);
            assert!(paired.bars.is_empty());
            assert_eq!(paired.frames, t.layout_framed(area));
        }
        let area = Rect { cols: 2, ..full() };
        assert_eq!(t.stack_bars(area).len(), 1, "two border corners fit");
    }

    #[test]
    fn paired_geometry_matches_single_output_walks() {
        for active in 0..=3 {
            let tree = CenterTree::Split {
                dir: Dir::Row,
                children: vec![
                    Branch {
                        weight: 1.0,
                        child: CenterTree::Leaf(1),
                    },
                    Branch {
                        weight: 1.0,
                        child: CenterTree::Stack {
                            panes: vec![2, 3, 4],
                            active,
                        },
                    },
                ],
            };
            for cols in [0, 1, 2, 3, 10, 100] {
                for rows in [0, 1, 5, 6, 40] {
                    let area = Rect {
                        x: 3,
                        y: 7,
                        cols,
                        rows,
                    };
                    let paired = tree.layout_framed_with_bars(area);
                    assert_eq!(paired.frames, tree.layout_framed(area));
                    assert_eq!(paired.bars, tree.stack_bars(area));
                    assert_eq!(
                        paired
                            .frames
                            .iter()
                            .map(|(p, r, _)| (*p, *r))
                            .collect::<Vec<_>>(),
                        tree.layout(area),
                    );
                }
            }
        }
    }

    #[test]
    fn activate_stack_member_expands_the_clicked_pane() {
        let mut t = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(1),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Stack {
                        panes: vec![2, 3],
                        active: 1,
                    },
                },
            ],
        };
        assert!(t.activate_stack_member(2));
        assert_eq!(t.layout(full())[1].0, 2);
        // A tiled leaf is not a stack member; a missing pane isn't either.
        assert!(!t.activate_stack_member(1));
        assert!(!t.activate_stack_member(99));
    }

    #[test]
    fn split_wraps_the_target_leaf() {
        let mut t = CenterTree::single(1);
        assert!(t.split(1, Dir::Row, 2));
        // 1 and 2 side by side.
        let l = t.layout(full());
        assert_eq!(l.len(), 2);
        assert_eq!(l[0].0, 1);
        assert_eq!(l[1].0, 2);
        // Split again on pane 2, vertically.
        assert!(t.split(2, Dir::Col, 3));
        assert_eq!(t.pane_ids(), vec![1, 2, 3]);
        // Splitting a missing pane is a no-op.
        assert!(!t.split(99, Dir::Row, 4));
    }

    #[test]
    fn remap_rewrites_leaf_ids() {
        let mut t = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(5),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(6),
                },
            ],
        };
        let mut next = 100;
        t.remap(&mut |_| {
            next += 1;
            next
        });
        assert_eq!(t.pane_ids(), vec![101, 102]);
    }

    #[test]
    fn remove_collapses_single_child_splits() {
        let mut t = CenterTree::single(1);
        t.split(1, Dir::Row, 2);
        t.split(2, Dir::Col, 3); // 1 | (2 / 3)
        assert_eq!(t.pane_ids(), vec![1, 2, 3]);

        // Remove 3 -> the (2/3) split collapses to Leaf(2): 1 | 2.
        assert!(t.remove(3));
        assert_eq!(t.pane_ids(), vec![1, 2]);
        // Remove 2 -> the root split collapses to Leaf(1).
        assert!(t.remove(2));
        assert_eq!(t, CenterTree::Leaf(1));
        // Removing the sole leaf returns false (caller closes the tab).
        assert!(!t.remove(1));
    }

    #[test]
    fn remove_drops_emptied_nested_stack() {
        let mut t = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(1),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Stack {
                        panes: vec![2],
                        active: 0,
                    },
                },
            ],
        };
        assert!(t.remove(2));
        assert_eq!(t, CenterTree::Leaf(1));
    }

    #[test]
    fn remove_from_multi_pane_stack_keeps_stack() {
        let mut t = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(1),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Stack {
                        panes: vec![2, 3],
                        active: 1,
                    },
                },
            ],
        };
        assert!(t.remove(3));
        assert_eq!(t.pane_ids(), vec![1, 2]);
        assert!(!t.remove(99));
    }

    #[test]
    fn remove_root_stack_last_pane_refuses() {
        let mut t = CenterTree::Stack {
            panes: vec![1],
            active: 0,
        };
        assert!(!t.remove(1));
        assert_eq!(t.pane_ids(), vec![1]);
    }

    #[test]
    fn remove_refuses_last_pane_of_degenerate_one_child_root_split() {
        // A persisted/imported tree can hold a one-child split (never minted
        // by `split`). Removing its only pane would leave a pane-less tab.
        let json = r#"{"Split":{"dir":"Row","children":[{"weight":1.0,"child":{"Leaf":1}}]}}"#;
        let mut t: CenterTree = serde_json::from_str(json).unwrap();
        assert!(!t.remove(1));
        assert_eq!(t.pane_ids(), vec![1]);
        // Same when the only sibling is an empty (pane-less) split.
        let mut with_empty = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(1),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Split {
                        dir: Dir::Row,
                        children: vec![],
                    },
                },
            ],
        };
        assert!(!with_empty.remove(1));
        assert_eq!(with_empty.pane_ids(), vec![1]);
        // A one-child split nested in a real split is still removable as a
        // unit, and the parent collapses as usual.
        let mut nested = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(1),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Split {
                        dir: Dir::Col,
                        children: vec![Branch {
                            weight: 1.0,
                            child: CenterTree::Leaf(2),
                        }],
                    },
                },
            ],
        };
        assert!(nested.remove(2));
        assert_eq!(nested, CenterTree::Leaf(1));
        // An empty split has nothing to remove.
        let mut empty = CenterTree::Split {
            dir: Dir::Row,
            children: vec![],
        };
        assert!(!empty.remove(1));
    }

    #[test]
    fn neighbor_navigates_geometrically() {
        // 1 | 2 side by side; 2 split into 2 (top) / 3 (bottom).
        let mut t = CenterTree::single(1);
        t.split(1, Dir::Row, 2);
        t.split(2, Dir::Col, 3);
        let l = t.layout(full());
        // From 1, Right reaches the right column (its top pane, 2).
        assert_eq!(neighbor(&l, 1, Move::Right), Some(2));
        // From 2 (top-right), Down reaches 3 (bottom-right).
        assert_eq!(neighbor(&l, 2, Move::Down), Some(3));
        // From 3, Left reaches the left column (1).
        assert_eq!(neighbor(&l, 3, Move::Left), Some(1));
        // Nothing to the left of 1.
        assert_eq!(neighbor(&l, 1, Move::Left), None);
    }

    // Weight of the branch whose subtree contains `pane`, at the given split.
    fn weight_of(children: &[Branch], idx: usize) -> f32 {
        children[idx].weight
    }

    #[test]
    fn resize_grows_the_focused_pane_toward_the_direction() {
        // 1 | 2 side by side (a Row split), even weights.
        let mut t = CenterTree::single(1);
        t.split(1, Dir::Row, 2);
        assert_eq!(
            t.resize(1, Move::Right, RESIZE_STEP),
            ResizeOutcome::Resized
        );
        if let CenterTree::Split { children, .. } = &t {
            // Focused (child 0) grew, neighbour (child 1) shrank; sum conserved.
            assert!(weight_of(children, 0) > weight_of(children, 1));
            assert!((weight_of(children, 0) + weight_of(children, 1) - 2.0).abs() < 1e-4);
        } else {
            panic!("expected split");
        }
    }

    #[test]
    fn resize_cannot_eliminate_a_pane() {
        let mut t = CenterTree::single(1);
        t.split(1, Dir::Row, 2);
        // Hammer resize-right until it stops moving.
        let mut last = ResizeOutcome::Resized;
        for _ in 0..1000 {
            last = t.resize(1, Move::Right, RESIZE_STEP);
            if last == ResizeOutcome::AtLimit {
                break;
            }
        }
        assert_eq!(last, ResizeOutcome::AtLimit);
        if let CenterTree::Split { children, .. } = &t {
            let pair = weight_of(children, 0) + weight_of(children, 1);
            // The neighbour never dropped below the minimum share.
            assert!(weight_of(children, 1) >= MIN_SHARE * pair - 1e-4);
            assert!(weight_of(children, 1) > 0.0);
        } else {
            panic!("expected split");
        }
    }

    #[test]
    fn resize_single_pane_and_wrong_axis_are_no_ops() {
        // A single pane: nothing to resize, any direction.
        let mut t = CenterTree::single(7);
        for mv in [Move::Left, Move::Right, Move::Up, Move::Down] {
            assert_eq!(t.resize(7, mv, RESIZE_STEP), ResizeOutcome::NoTarget);
        }
        // A row split has no vertical neighbour: resize-up/down is a no-op, but
        // resize-left/right work.
        let mut t = CenterTree::single(1);
        t.split(1, Dir::Row, 2);
        assert_eq!(t.resize(1, Move::Up, RESIZE_STEP), ResizeOutcome::NoTarget);
        assert_eq!(
            t.resize(1, Move::Down, RESIZE_STEP),
            ResizeOutcome::NoTarget
        );
        assert_eq!(
            t.resize(1, Move::Left, RESIZE_STEP),
            ResizeOutcome::NoTarget
        ); // 1 is leftmost
        assert_eq!(
            t.resize(1, Move::Right, RESIZE_STEP),
            ResizeOutcome::Resized
        );
    }

    #[test]
    fn resize_bubbles_up_to_the_matching_axis_ancestor() {
        // Row[ Leaf(1), Col[ Leaf(2), Leaf(3) ] ] — pane 2 is top of the right column.
        let mut t = CenterTree::single(1);
        t.split(1, Dir::Row, 2);
        t.split(2, Dir::Col, 3);
        // resize-left from 2: no Row neighbour inside the inner Col; bubbles up
        // to the root Row and shrinks the left pane (1), growing the column.
        assert_eq!(t.resize(2, Move::Left, RESIZE_STEP), ResizeOutcome::Resized);
        if let CenterTree::Split { children, dir } = &t {
            assert_eq!(*dir, Dir::Row);
            assert!(weight_of(children, 1) > weight_of(children, 0)); // column grew
        } else {
            panic!("expected split");
        }
        // resize-right from 2: the column is the rightmost child — nothing to eat.
        assert_eq!(
            t.resize(2, Move::Right, RESIZE_STEP),
            ResizeOutcome::NoTarget
        );
        // resize-down from 2: the inner Col has 3 below it.
        assert_eq!(t.resize(2, Move::Down, RESIZE_STEP), ResizeOutcome::Resized);
    }

    #[test]
    fn resize_targets_a_stacks_branch() {
        // Row[ Leaf(1), Stack{[2,3], active 0} ].
        let mut t = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(1),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Stack {
                        panes: vec![2, 3],
                        active: 0,
                    },
                },
            ],
        };
        // Resizing from the visible stack member grows the stack's whole branch.
        assert_eq!(t.resize(2, Move::Left, RESIZE_STEP), ResizeOutcome::Resized);
        if let CenterTree::Split { children, .. } = &t {
            assert!(weight_of(children, 1) > weight_of(children, 0));
        } else {
            panic!("expected split");
        }
    }

    #[test]
    fn swap_exchanges_positions_keeping_slot_weights() {
        // 1 | 2 with a 70/30 split.
        let mut t = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 0.7,
                    child: CenterTree::Leaf(1),
                },
                Branch {
                    weight: 0.3,
                    child: CenterTree::Leaf(2),
                },
            ],
        };
        assert!(t.swap(1, 2));
        // Positions exchanged; each pane adopts the OTHER slot's weight.
        if let CenterTree::Split { children, .. } = &t {
            assert_eq!(children[0].child, CenterTree::Leaf(2));
            assert_eq!(children[1].child, CenterTree::Leaf(1));
            assert!((weight_of(children, 0) - 0.7).abs() < 1e-6); // wide slot kept its weight
            assert!((weight_of(children, 1) - 0.3).abs() < 1e-6);
        } else {
            panic!("expected split");
        }
        // Swapping with self or a missing pane is a no-op.
        assert!(!t.swap(1, 1));
        assert!(!t.swap(1, 99));
    }

    #[test]
    fn swap_is_correct_when_a_real_pane_has_id_u32_max() {
        // Corrupt resurrect JSON could carry a pane id of u32::MAX. A swap of
        // two other panes must not mistake that real pane for a placeholder.
        let mut t = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(PaneId::MAX),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(1),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(2),
                },
            ],
        };
        assert!(t.swap(1, 2));
        assert_eq!(t.pane_ids(), vec![PaneId::MAX, 2, 1]);
        // And the u32::MAX pane itself swaps like any other.
        assert!(t.swap(PaneId::MAX, 1));
        assert_eq!(t.pane_ids(), vec![1, 2, PaneId::MAX]);
    }

    #[test]
    fn swap_within_one_stack_is_a_noop() {
        // Two members of one stack share a positional slot: nothing to swap.
        let mut t = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(1),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Stack {
                        panes: vec![2, 3],
                        active: 0,
                    },
                },
            ],
        };
        let before = t.clone();
        assert!(!t.swap(2, 3));
        assert_eq!(t, before);
    }

    #[test]
    fn anchor_beside_a_real_u32_max_pane_keeps_every_pane() {
        let mut t = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(PaneId::MAX),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(1),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(2),
                },
            ],
        };
        assert!(t.anchor(2, PaneId::MAX, Side::Right));
        assert_eq!(t.pane_ids(), vec![PaneId::MAX, 2, 1]);
    }

    #[test]
    fn swap_agrees_with_focus_neighbour() {
        // For any pair the geometry walk resolves, swapping toward that direction
        // exchanges exactly the pane focus would land on.
        let mut t = CenterTree::single(1);
        t.split(1, Dir::Row, 2);
        t.split(2, Dir::Col, 3); // 1 | (2 / 3)
        let l = t.layout(full());
        // focus-down from 2 lands on 3.
        let n = neighbor(&l, 2, Move::Down).unwrap();
        assert_eq!(n, 3);
        assert!(t.swap(2, n));
        // 2 and 3 exchanged their slots.
        assert_eq!(t.pane_ids(), vec![1, 3, 2]);
    }

    #[test]
    fn anchor_reanchors_a_pane_on_an_edge() {
        // 1 | 2 side by side. Drag 1 onto the bottom edge of 2 → 2's slot becomes
        // a column split with 2 above 1.
        let mut t = CenterTree::single(1);
        t.split(1, Dir::Row, 2);
        assert!(t.anchor(1, 2, Side::Bottom));
        // The whole tree is now Col[ 2, 1 ] (1 was the only other pane, so the
        // root collapsed to Leaf(2) then re-split).
        match &t {
            CenterTree::Split { dir, children } => {
                assert_eq!(*dir, Dir::Col);
                assert_eq!(children[0].child, CenterTree::Leaf(2));
                assert_eq!(children[1].child, CenterTree::Leaf(1));
            }
            other => panic!("expected a column split, got {other:?}"),
        }
    }

    #[test]
    fn anchor_left_and_right_choose_row_order() {
        // 1 | 2 | 3 in a row. Drag 3 onto the left edge of 1.
        let mut t = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(1),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(2),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(3),
                },
            ],
        };
        assert!(t.anchor(3, 1, Side::Left));
        // 1's slot becomes Row[3, 1]; the outer row is now [ [3,1], 2 ].
        let ids = t.pane_ids();
        assert_eq!(ids, vec![3, 1, 2]);
    }

    #[test]
    fn anchor_rejects_self_and_missing_and_sole_pane() {
        let mut t = CenterTree::single(1);
        t.split(1, Dir::Row, 2);
        assert!(!t.anchor(1, 1, Side::Left)); // onto itself
        assert!(!t.anchor(1, 99, Side::Left)); // missing target
        // Sole pane can't be lifted.
        let mut single = CenterTree::single(5);
        assert!(!single.anchor(5, 5, Side::Top));
    }

    #[test]
    fn swap_moves_a_whole_stack_as_a_unit() {
        // Row[ Leaf(1), Stack{[2,3], active 0} ] — swap the leaf with the stack.
        let mut t = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 0.4,
                    child: CenterTree::Leaf(1),
                },
                Branch {
                    weight: 0.6,
                    child: CenterTree::Stack {
                        panes: vec![2, 3],
                        active: 0,
                    },
                },
            ],
        };
        assert!(t.swap(1, 2)); // 2 is the visible stack member
        if let CenterTree::Split { children, .. } = &t {
            // The whole stack moved to slot 0 (keeping slot 0's weight), the leaf to slot 1.
            assert!(matches!(children[0].child, CenterTree::Stack { .. }));
            assert_eq!(children[1].child, CenterTree::Leaf(1));
            assert!((weight_of(children, 0) - 0.4).abs() < 1e-6);
        } else {
            panic!("expected split");
        }
    }

    #[test]
    fn zero_weight_split_falls_back_to_equal_shares() {
        // Regression: an imported layout whose weights are all 0 took the
        // "no positive weight" fallback for the total but not for each child,
        // so every non-last child got 0 cells and the last took the whole rect.
        let t = pair(Dir::Row, [1, 2], [0.0, 0.0]);
        let l = t.layout(full());
        assert_eq!(l[0].1.cols, 50, "{l:?}");
        assert_eq!(l[1].1.cols, 50, "{l:?}");
        assert_eq!(l[1].1.x, 50);
    }

    #[test]
    fn resizing_restored_zero_weight_split_initializes_equal_weights() {
        // session::Tab::from_row restores persisted pane_tree values directly;
        // named-layout import already replaces nonpositive weights.
        let mut t: CenterTree = serde_json::from_str(
            r#"{"Split":{"dir":"Row","children":[{"weight":0.0,"child":{"Leaf":1}},
              {"weight":0.0,"child":{"Leaf":2}}]}}"#,
        )
        .unwrap();

        assert_eq!(
            t.resize(1, Move::Right, RESIZE_STEP),
            ResizeOutcome::Resized
        );
        let l = t.layout(full());
        assert_eq!(l[0].1.cols, 56, "{l:?}");
        assert_eq!(l[1].1.cols, 44, "{l:?}");
        assert_eq!(l[1].1.x, 56);
    }

    #[test]
    fn swap_within_one_stack_is_a_noop_not_a_panic() {
        // Regression: two members of the same stack share one positional
        // node; lifting it for `a` left `b` unfindable and `expect` panicked.
        let mut t = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(1),
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Stack {
                        panes: vec![2, 3],
                        active: 0,
                    },
                },
            ],
        };
        let original = t.clone();
        assert!(!t.swap(2, 3));
        assert_eq!(t, original);
    }

    #[test]
    fn remove_before_active_keeps_the_same_member_expanded() {
        // Regression: removing a member before `active` shifted indices but
        // left `active` unchanged, so a different pane became the expanded one.
        let mut t = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::Stack {
                        panes: vec![1, 2, 3, 4],
                        active: 2,
                    },
                },
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(5),
                },
            ],
        };
        assert!(t.remove(1));
        let CenterTree::Split { children, .. } = &t else {
            panic!("expected split")
        };
        assert_eq!(
            children[0].child,
            CenterTree::Stack {
                panes: vec![2, 3, 4],
                active: 1,
            }
        );
        // Removing the expanded member itself still clamps into range.
        let mut s = CenterTree::Stack {
            panes: vec![1, 2, 3],
            active: 2,
        };
        assert!(s.remove(3));
        assert_eq!(
            s,
            CenterTree::Stack {
                panes: vec![1, 2],
                active: 1,
            }
        );
    }

    #[test]
    fn serde_roundtrip_preserves_the_tree() {
        let t = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: CenterTree::Leaf(1),
                },
                Branch {
                    weight: 2.0,
                    child: CenterTree::Stack {
                        panes: vec![2, 3],
                        active: 0,
                    },
                },
            ],
        };
        let json = serde_json::to_string(&t).unwrap();
        let back: CenterTree = serde_json::from_str(&json).unwrap();
        assert_eq!(t, back);
    }

    // ------------------------------------------------ remove / swap hardening

    fn leaf(p: PaneId) -> CenterTree {
        CenterTree::Leaf(p)
    }

    fn stack(panes: &[PaneId], active: usize) -> CenterTree {
        CenterTree::Stack {
            panes: panes.to_vec(),
            active,
        }
    }

    fn split(dir: Dir, children: Vec<CenterTree>) -> CenterTree {
        CenterTree::Split {
            dir,
            children: children
                .into_iter()
                .map(|child| Branch { weight: 1.0, child })
                .collect(),
        }
    }

    #[test]
    fn remove_sole_member_of_nested_stack_collapses_the_branch() {
        // The reachable-from-the-TUI bug: an imported `Row[a, Stack[b, c]]`
        // after closing c leaves `Stack[b]`; closing b used to empty the stack
        // in place and report failure, leaving a blank hole.
        let mut t = split(Dir::Row, vec![leaf(1), stack(&[2], 0)]);
        assert!(t.remove(2));
        assert_eq!(t, leaf(1));

        let mut t = split(Dir::Row, vec![leaf(1), stack(&[2, 3], 1)]);
        assert!(t.remove(3));
        assert_eq!(t, split(Dir::Row, vec![leaf(1), stack(&[2], 0)]));
        assert!(t.remove(2));
        assert_eq!(t, leaf(1));
    }

    #[test]
    fn remove_sole_root_stack_member_is_refused_unchanged() {
        let mut t = stack(&[7], 0);
        assert!(!t.remove(7));
        assert_eq!(t, stack(&[7], 0));
        let mut t = leaf(7);
        assert!(!t.remove(7));
        assert_eq!(t, leaf(7));
    }

    #[test]
    fn remove_never_empties_a_one_child_split() {
        // A malformed split with a single branch is not made emptier.
        let mut t = split(Dir::Row, vec![leaf(1)]);
        assert!(!t.remove(1));
        assert_eq!(t, split(Dir::Row, vec![leaf(1)]));
        let mut t = split(Dir::Row, vec![stack(&[1], 0)]);
        assert!(!t.remove(1));
        assert_eq!(t, split(Dir::Row, vec![stack(&[1], 0)]));
    }

    #[test]
    fn remove_earlier_member_keeps_the_expanded_pane() {
        let mut t = stack(&[1, 2, 3], 2);
        assert!(t.remove(1));
        assert_eq!(t, stack(&[2, 3], 1), "active still points at pane 3");
        // Removing the expanded member keeps the slot (the next one slides in).
        let mut t = stack(&[1, 2, 3], 1);
        assert!(t.remove(2));
        assert_eq!(t, stack(&[1, 3], 1));
        // Removing the expanded last member clamps.
        let mut t = stack(&[1, 2, 3], 2);
        assert!(t.remove(3));
        assert_eq!(t, stack(&[1, 2], 1));
        // A later member leaves `active` alone.
        let mut t = stack(&[1, 2, 3], 0);
        assert!(t.remove(3));
        assert_eq!(t, stack(&[1, 2], 0));
    }

    #[test]
    fn anchor_sole_nested_stack_member() {
        let mut t = split(Dir::Row, vec![leaf(1), stack(&[2], 0)]);
        assert!(t.anchor(2, 1, Side::Left));
        assert_eq!(t, split(Dir::Row, vec![leaf(2), leaf(1)]));
        // Dragging the sole member of the only stack has nowhere to go.
        let mut t = stack(&[2], 0);
        assert!(!t.anchor(2, 2, Side::Left));
        assert_eq!(t, stack(&[2], 0));
    }

    #[test]
    fn anchor_failure_leaves_the_tree_untouched() {
        // A root stack with one member plus a bogus target.
        let mut t = stack(&[2], 0);
        assert!(!t.anchor(2, 9, Side::Top));
        assert_eq!(t, stack(&[2], 0));
        let mut t = split(Dir::Col, vec![leaf(1), leaf(2)]);
        assert!(!t.anchor(1, 9, Side::Top));
        assert_eq!(t, split(Dir::Col, vec![leaf(1), leaf(2)]));
    }

    #[test]
    fn swap_within_one_stack_reorders_members() {
        // Root stack.
        let mut t = stack(&[1, 2, 3], 0);
        assert!(t.swap(1, 3));
        assert_eq!(
            t,
            stack(&[3, 2, 1], 2),
            "the expanded pane (1) moved with it"
        );
        // Nested stack: `active` follows the pane id, not the index.
        let mut t = split(Dir::Row, vec![leaf(9), stack(&[1, 2, 3], 1)]);
        assert!(t.swap(1, 2));
        assert_eq!(
            t,
            split(Dir::Row, vec![leaf(9), stack(&[2, 1, 3], 0)]),
            "pane 2 was expanded and still is"
        );
        // Neither member expanded: `active` is untouched.
        let mut t = stack(&[1, 2, 3], 2);
        assert!(t.swap(1, 2));
        assert_eq!(t, stack(&[2, 1, 3], 2));
    }

    #[test]
    fn swap_member_with_outside_leaf_moves_whole_stack() {
        let mut t = split(Dir::Row, vec![leaf(9), stack(&[1, 2], 1)]);
        assert!(t.swap(2, 9));
        assert_eq!(t, split(Dir::Row, vec![stack(&[1, 2], 1), leaf(9)]));
    }

    #[test]
    fn swap_deeply_nested_panes_exchange_slots() {
        // (1 / 2) | (3 / (4 | 5)): swap 2 with 5 across different subtrees.
        let mut t = split(
            Dir::Row,
            vec![
                split(Dir::Col, vec![leaf(1), leaf(2)]),
                split(
                    Dir::Col,
                    vec![leaf(3), split(Dir::Row, vec![leaf(4), leaf(5)])],
                ),
            ],
        );
        assert!(t.swap(2, 5));
        assert_eq!(t.pane_ids(), vec![1, 5, 3, 4, 2]);
        assert!(t.swap(5, 2));
        assert_eq!(t.pane_ids(), vec![1, 2, 3, 4, 5]);
    }

    /// A deterministic generator, so the property tests need no dependency.
    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) % n.max(1)
        }
    }

    /// A random tree over a small id range (so duplicates happen), including
    /// shapes no well-formed tree has: empty and one-member stacks, empty and
    /// one-child splits, a stack `active` out of range, the sentinel id.
    fn random_tree(rng: &mut Rng, depth: u32) -> CenterTree {
        let id = |rng: &mut Rng| match rng.below(30) {
            0 => PaneId::MAX,
            n => (n % 7) as PaneId,
        };
        match if depth == 0 {
            rng.below(2)
        } else {
            rng.below(5)
        } {
            0 => leaf(id(rng)),
            1 => CenterTree::Stack {
                panes: (0..rng.below(4)).map(|_| id(rng)).collect(),
                active: rng.below(5) as usize,
            },
            _ => split(
                if rng.below(2) == 0 {
                    Dir::Row
                } else {
                    Dir::Col
                },
                (0..rng.below(4))
                    .map(|_| random_tree(rng, depth - 1))
                    .collect(),
            ),
        }
    }

    #[test]
    fn remove_false_never_mutates() {
        let mut rng = Rng(0x1234_5678_9ABC_DEF1);
        let (mut removed, mut refused) = (0, 0);
        for _ in 0..4000 {
            let t = random_tree(&mut rng, 3);
            let target = match rng.below(8) {
                0 => PaneId::MAX,
                n => (n % 8) as PaneId,
            };
            let mut after = t.clone();
            if after.remove(target) {
                removed += 1;
            } else {
                refused += 1;
                assert_eq!(after, t, "remove({target}) returned false but mutated");
            }
        }
        assert!(removed > 200 && refused > 200, "{removed}/{refused}");
    }

    #[test]
    fn swap_and_anchor_never_panic_and_false_never_mutates() {
        let mut rng = Rng(0xFEED_FACE_CAFE_BEEF);
        let (mut swapped, mut anchored) = (0, 0);
        for _ in 0..4000 {
            let t = random_tree(&mut rng, 3);
            let (a, b) = (rng.below(8) as PaneId, rng.below(8) as PaneId);
            let mut after = t.clone();
            if after.swap(a, b) {
                swapped += 1;
                let mut before = t.pane_ids();
                let mut now = after.pane_ids();
                before.sort_unstable();
                now.sort_unstable();
                assert_eq!(before, now, "swap({a},{b}) changed the pane multiset");
            } else {
                assert_eq!(after, t, "swap({a},{b}) returned false but mutated");
            }
            let side = [Side::Left, Side::Right, Side::Top, Side::Bottom][rng.below(4) as usize];
            let mut after = t.clone();
            if after.anchor(a, b, side) {
                anchored += 1;
            } else {
                assert_eq!(after, t, "anchor({a},{b}) returned false but mutated");
            }
        }
        assert!(swapped > 100 && anchored > 100, "{swapped}/{anchored}");
    }
}
