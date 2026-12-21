//! Repairing trees the host has already written.
//!
//! Real databases contain trees the model would reject. The host's
//! `CenterTree::remove` used to empty a one-member stack in place and report
//! failure, so closing the last member of a nested stack left `Stack[]` inside
//! a split, and the next persist wrote it down. The host *keeps* such a tree
//! on load (`Tab::from_row` only falls back when the JSON does not parse); a
//! loader that threw the whole tab away for a blank hole would lose every other
//! pane's daemon session — neither reattached nor killed.
//!
//! [`repair_tree`] keeps what is there: it prunes what cannot be drawn and
//! fixes what is merely inconsistent, and degrades only when *nothing*
//! survives.

use std::collections::BTreeSet;

use crate::center::{Branch, CenterTree, PaneId};
use crate::geom::Rect;

use super::{MAX_TREE_DEPTH, MAX_WEIGHT, is_local_id};

/// A tree the model accepts, made from `tree` by:
///
/// * dropping empty stacks and empty splits (the host's blank holes);
/// * dropping a repeated leaf (the first occurrence wins) and leaves in the
///   reserved id range;
/// * moving a stack's `active` back into range — and keeping the *same pane*
///   expanded when members before it were dropped;
/// * replacing a weight that is NaN, infinite, negative or absurdly large
///   with `1.0`;
/// * collapsing a split left with one child into that child;
/// * dropping anything nested deeper than [`MAX_TREE_DEPTH`].
///
/// `None` only when no leaf survives. A one-member stack is left as it is:
/// it lays out like a leaf, but its serialized form is what the host wrote.
/// Never recurses deeper than the depth limit, so it is safe on hostile input.
pub fn repair_tree(tree: &CenterTree) -> Option<CenterTree> {
    walk(tree, &mut BTreeSet::new(), 0)
}

fn walk(tree: &CenterTree, seen: &mut BTreeSet<PaneId>, depth: usize) -> Option<CenterTree> {
    if depth > MAX_TREE_DEPTH {
        return None;
    }
    match tree {
        CenterTree::Leaf(p) => {
            (!is_local_id(*p) && seen.insert(*p)).then_some(CenterTree::Leaf(*p))
        }
        CenterTree::Stack { panes, active } => {
            let expanded = panes.get(*active).copied();
            let kept: Vec<PaneId> = panes
                .iter()
                .copied()
                .filter(|p| !is_local_id(*p) && seen.insert(*p))
                .collect();
            if kept.is_empty() {
                return None;
            }
            let active = expanded
                .and_then(|e| kept.iter().position(|p| *p == e))
                .unwrap_or_else(|| (*active).min(kept.len() - 1));
            Some(CenterTree::Stack {
                panes: kept,
                active,
            })
        }
        CenterTree::Split { dir, children } => {
            let mut kept: Vec<Branch> = children
                .iter()
                .filter_map(|b| {
                    let weight = if b.weight.is_finite() && (0.0..=MAX_WEIGHT).contains(&b.weight) {
                        b.weight
                    } else {
                        1.0
                    };
                    walk(&b.child, seen, depth + 1).map(|child| Branch { weight, child })
                })
                .collect();
            match kept.len() {
                0 => None,
                1 => kept.pop().map(|b| b.child),
                _ => Some(CenterTree::Split {
                    dir: *dir,
                    children: kept,
                }),
            }
        }
    }
}

/// The pane the host focuses when a tab's focused pane is stale
/// (`sidebar_activate::repair_stale_focus`): the *visible* pane with the
/// smallest `x` over `center`, the first of a tie. Not the first leaf in tree
/// order — the two differ when the tree starts with a stack whose expanded
/// member is not its first.
pub fn leftmost_visible(tree: &CenterTree, center: Rect) -> Option<PaneId> {
    tree.layout(center)
        .iter()
        .min_by_key(|(_, r)| r.x)
        .map(|(id, _)| *id)
}
