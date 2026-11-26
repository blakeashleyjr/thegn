//! Typed failures: invariant [`Violation`]s and rejected-op [`OpError`]s.

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::center::{CenterTree, PaneId};

use super::{GroupId, MAX_TREE_DEPTH, MAX_WEIGHT, TabId};

/// Which kind of id an error is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdKind {
    Group,
    Tab,
    Pane,
}

impl fmt::Display for IdKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            IdKind::Group => "group",
            IdKind::Tab => "tab",
            IdKind::Pane => "pane",
        })
    }
}

/// How a pane tree is structurally broken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TreeFault {
    /// The same pane id appears as two leaves.
    DuplicateLeaf(PaneId),
    /// A split with no children (lays out to nothing).
    EmptySplit,
    /// A stack with no members.
    EmptyStack,
    /// A stack whose `active` is past its last member.
    StackActiveOutOfRange,
    /// A branch weight that is NaN, infinite, negative or absurdly large
    /// (past [`MAX_WEIGHT`], where a sum of weights would overflow `f32`).
    BadWeight,
    /// A split with a single branch: it lays out like its child but is not
    /// what any edit produces. [`CenterTree::remove`] collapses these.
    SingleChildSplit,
    /// Nested deeper than [`MAX_TREE_DEPTH`]; refused before anything
    /// recurses over it.
    TooDeep,
}

impl TreeFault {
    /// The first structural fault of `tree`, if any. Recursion is bounded by
    /// [`MAX_TREE_DEPTH`], so this is safe to run on hostile input before any
    /// other walk of the tree.
    pub fn of(tree: &CenterTree) -> Option<TreeFault> {
        fn walk(t: &CenterTree, seen: &mut BTreeSet<PaneId>, depth: usize) -> Option<TreeFault> {
            if depth > MAX_TREE_DEPTH {
                return Some(TreeFault::TooDeep);
            }
            match t {
                CenterTree::Leaf(p) => (!seen.insert(*p)).then_some(TreeFault::DuplicateLeaf(*p)),
                CenterTree::Stack { panes, active } => {
                    if panes.is_empty() {
                        return Some(TreeFault::EmptyStack);
                    }
                    if *active >= panes.len() {
                        return Some(TreeFault::StackActiveOutOfRange);
                    }
                    panes
                        .iter()
                        .find(|p| !seen.insert(**p))
                        .map(|p| TreeFault::DuplicateLeaf(*p))
                }
                CenterTree::Split { children, .. } => {
                    if children.is_empty() {
                        return Some(TreeFault::EmptySplit);
                    }
                    if children.len() == 1 {
                        return Some(TreeFault::SingleChildSplit);
                    }
                    children.iter().find_map(|b| {
                        if !b.weight.is_finite() || b.weight < 0.0 || b.weight > MAX_WEIGHT {
                            return Some(TreeFault::BadWeight);
                        }
                        walk(&b.child, seen, depth + 1)
                    })
                }
            }
        }
        walk(tree, &mut BTreeSet::new(), 0)
    }
}

/// A broken model invariant, as reported by `SessionModel::validate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Violation {
    /// The model was written by a newer schema than this build understands.
    UnsupportedSchema(u32),
    ActiveGroupOutOfRange {
        active: usize,
        len: usize,
    },
    /// Two groups share a display name.
    DuplicateGroupName(String),
    /// A group with no tabs.
    EmptyGroup(GroupId),
    ActiveTabOutOfRange {
        group: GroupId,
        active: usize,
        len: usize,
    },
    /// An id used twice within its kind.
    DuplicateId {
        kind: IdKind,
        id: u32,
    },
    /// `u32::MAX`, which the tree's swap/anchor use as a sentinel.
    ReservedId {
        kind: IdKind,
        id: u32,
    },
    MalformedTree {
        tab: TabId,
        fault: TreeFault,
    },
    LeafWithoutSlot {
        tab: TabId,
        pane: PaneId,
    },
    SlotWithoutLeaf {
        tab: TabId,
        pane: PaneId,
    },
    /// The tab's `focused` is not one of its leaves.
    FocusNotLive {
        tab: TabId,
        pane: PaneId,
    },
    /// An id at or above the high-water counter, so it could be minted again.
    CounterBehind {
        kind: IdKind,
        next: u32,
        used: u32,
    },
    /// A counter past the real id range: no further id of that kind can be
    /// minted.
    CounterOverflow {
        kind: IdKind,
        next: u32,
    },
    /// One daemon session attached to two panes: closing either would kill
    /// the other's process.
    DuplicateSession(String),
    /// The strip ratio is non-finite or outside its supported range.
    BadPinStripRatio,
    /// A group with an empty name.
    EmptyGroupName(GroupId),
    /// A tab with an empty title.
    EmptyTabTitle(TabId),
    /// A name, title or path longer than [`MAX_TEXT_LEN`](super::MAX_TEXT_LEN).
    TextTooLong,
    /// More groups than [`MAX_GROUPS`](super::MAX_GROUPS).
    TooManyGroups(usize),
    /// A group with more tabs than [`MAX_TABS_PER_GROUP`](super::MAX_TABS_PER_GROUP).
    TooManyTabs(GroupId),
    /// A tab with more panes than [`MAX_PANES_PER_TAB`](super::MAX_PANES_PER_TAB).
    TooManyPanes(TabId),
    /// The per-workspace active-group memory names a group that is gone or
    /// belongs to another workspace.
    StaleWorkspaceActive(String),
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Violation::UnsupportedSchema(v) => write!(f, "unsupported session schema {v}"),
            Violation::ActiveGroupOutOfRange { active, len } => {
                write!(f, "active group {active} out of range ({len} groups)")
            }
            Violation::DuplicateGroupName(n) => write!(f, "duplicate group name {n:?}"),
            Violation::EmptyGroup(g) => write!(f, "group {g} has no tabs"),
            Violation::ActiveTabOutOfRange { group, active, len } => {
                write!(
                    f,
                    "group {group}: active tab {active} out of range ({len} tabs)"
                )
            }
            Violation::DuplicateId { kind, id } => write!(f, "duplicate {kind} id {id}"),
            Violation::ReservedId { kind, id } => write!(f, "{kind} id {id} is reserved"),
            Violation::MalformedTree { tab, fault } => {
                write!(f, "tab {tab}: malformed tree ({fault:?})")
            }
            Violation::LeafWithoutSlot { tab, pane } => {
                write!(f, "tab {tab}: leaf {pane} has no slot")
            }
            Violation::SlotWithoutLeaf { tab, pane } => {
                write!(f, "tab {tab}: slot {pane} is not a leaf")
            }
            Violation::FocusNotLive { tab, pane } => {
                write!(f, "tab {tab}: focused pane {pane} is not a leaf")
            }
            Violation::CounterBehind { kind, next, used } => {
                write!(f, "{kind} counter {next} is not past used id {used}")
            }
            Violation::CounterOverflow { kind, next } => {
                write!(f, "{kind} counter {next} is past the id space")
            }
            Violation::DuplicateSession(s) => write!(f, "session {s:?} is attached twice"),
            Violation::EmptyGroupName(g) => write!(f, "group {g} has an empty name"),
            Violation::EmptyTabTitle(t) => write!(f, "tab {t} has an empty title"),
            Violation::TextTooLong => f.write_str("a name, title or path is too long"),
            Violation::TooManyGroups(n) => write!(f, "{n} groups is past the limit"),
            Violation::TooManyTabs(g) => write!(f, "group {g} has too many tabs"),
            Violation::TooManyPanes(t) => write!(f, "tab {t} has too many panes"),
            Violation::BadPinStripRatio => f.write_str("pin strip ratio is out of range"),
            Violation::StaleWorkspaceActive(w) => {
                write!(f, "workspace {w:?} remembers a group it does not hold")
            }
        }
    }
}

/// Why an op that is well formed did nothing. Distinct from the other
/// [`OpError`]s because the host answers these with a statusbar hint rather
/// than treating them as a fault.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoEffect {
    /// Swap with itself.
    SamePane,
    /// A resize whose neighbour is already at its minimum share.
    AtLimit,
    /// A resize with no matching-axis border on that side.
    NoTarget,
    /// A move/anchor the tree cannot perform (sole pane, same pane).
    NotRearrangeable,
}

/// An op the reducer rejected. The model is unchanged and its revision does
/// not move.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpError {
    UnknownGroup(GroupId),
    UnknownTab(TabId),
    UnknownPane(PaneId),
    /// A new id that is not the next one. The ids an op introduces, per kind,
    /// must be exactly the consecutive run starting at the model's counter (in
    /// any order), so a hostile op cannot skip ahead and burn the id space.
    /// Clients never see this: they send placeholders and the authority mints.
    IdNotFresh {
        kind: IdKind,
        id: u32,
        next: u32,
    },
    /// `u32::MAX` was offered as an id.
    ReservedId {
        kind: IdKind,
        id: u32,
    },
    /// A group name already taken.
    DuplicateGroupName(String),
    /// Closing the only pane of a tab: close the tab instead.
    LastPane {
        tab: TabId,
    },
    /// Closing the only tab of a group: close the group instead.
    LastTab {
        group: GroupId,
    },
    /// The tab already holds `MAX_PANES_PER_TAB` panes.
    PaneLimit {
        tab: TabId,
    },
    /// Only a tiled leaf can be split, not a stack member.
    NotSplittable(PaneId),
    /// The tree could not remove the pane. A well-formed tree with two or more
    /// panes always can; this guards a malformed one.
    NotRemovable(PaneId),
    /// An op naming two panes that live in different tabs.
    CrossTab {
        a: PaneId,
        b: PaneId,
    },
    /// An op on "the focused thing" with no active tab.
    NoActiveTab,
    /// A tab title must not be empty.
    EmptyTitle,
    /// A name, title or path is longer than [`MAX_TEXT_LEN`](super::MAX_TEXT_LEN).
    TextTooLong,
    /// A placeholder (local) id reached an authoritative model unresolved:
    /// the authority must mint real ids first ([`ClientIds::resolve`](super::ClientIds::resolve)).
    UnresolvedId {
        kind: IdKind,
        id: u32,
    },
    /// The id space of `kind` is used up.
    IdSpaceExhausted(IdKind),
    /// A client offered a real id where it must send a placeholder (an id at
    /// or above [`LOCAL_ID_BASE`](super::LOCAL_ID_BASE)).
    NotLocalId {
        kind: IdKind,
        id: u32,
    },
    /// A client op named a placeholder the authority never bound (its earlier
    /// op was rejected, or the id was never introduced).
    UnknownLocalId(u32),
    /// A client introduced a placeholder it had already used.
    LocalIdReused(u32),
    /// A client is tracking more placeholders than the authority will hold.
    TooManyLocalIds,
    /// A daemon session is already attached elsewhere in the model.
    SessionInUse(String),
    /// The pane already has a different session; respawn it instead.
    SessionConflict(PaneId),
    /// A drawer launch completed after its selected occupant or worktree changed.
    DrawerOccupantConflict(GroupId),
    /// A client named a daemon session; only the authority attaches sessions.
    AuthorityOnly,
    /// The group already holds `MAX_TABS_PER_GROUP` tabs.
    TabLimit {
        group: GroupId,
    },
    /// The session already holds `MAX_GROUPS` groups.
    GroupLimit,
    /// A reorder that is not a permutation of the current groups.
    BadOrder,
    /// The revision counter is at its maximum.
    RevisionExhausted,
    /// A supplied group or layout breaks an invariant.
    Malformed(Violation),
    NoEffect(NoEffect),
}

impl fmt::Display for OpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OpError::UnknownGroup(g) => write!(f, "unknown group {g}"),
            OpError::UnknownTab(t) => write!(f, "unknown tab {t}"),
            OpError::UnknownPane(p) => write!(f, "unknown pane {p}"),
            OpError::IdNotFresh { kind, id, next } => {
                write!(f, "{kind} id {id} is not fresh (next is {next})")
            }
            OpError::ReservedId { kind, id } => write!(f, "{kind} id {id} is reserved"),
            OpError::DuplicateGroupName(n) => write!(f, "group name {n:?} is taken"),
            OpError::LastPane { tab } => write!(f, "tab {tab} has only one pane; close the tab"),
            OpError::LastTab { group } => {
                write!(f, "group {group} has only one tab; close the group")
            }
            OpError::PaneLimit { tab } => write!(f, "tab {tab} is at the pane limit"),
            OpError::NotSplittable(p) => write!(f, "pane {p} cannot be split"),
            OpError::NotRemovable(p) => write!(f, "pane {p} cannot be removed from its tree"),
            OpError::CrossTab { a, b } => write!(f, "panes {a} and {b} are in different tabs"),
            OpError::NoActiveTab => f.write_str("no active tab"),
            OpError::EmptyTitle => f.write_str("tab title is empty"),
            OpError::TextTooLong => f.write_str("text is too long"),
            OpError::UnresolvedId { kind, id } => {
                write!(
                    f,
                    "{kind} id {id} is a placeholder the authority must resolve"
                )
            }
            OpError::IdSpaceExhausted(kind) => write!(f, "no {kind} ids left"),
            OpError::NotLocalId { kind, id } => {
                write!(f, "{kind} id {id} must be a placeholder from a client")
            }
            OpError::UnknownLocalId(id) => write!(f, "placeholder {id} is not bound"),
            OpError::LocalIdReused(id) => write!(f, "placeholder {id} was already used"),
            OpError::TooManyLocalIds => f.write_str("too many outstanding placeholders"),
            OpError::SessionInUse(s) => write!(f, "session {s:?} is already attached"),
            OpError::SessionConflict(p) => write!(f, "pane {p} already has a session"),
            OpError::DrawerOccupantConflict(g) => {
                write!(
                    f,
                    "drawer occupant changed before its session was attached in group {g}"
                )
            }
            OpError::AuthorityOnly => f.write_str("only the authority may attach sessions"),
            OpError::TabLimit { group } => write!(f, "group {group} is at the tab limit"),
            OpError::GroupLimit => f.write_str("the session is at the group limit"),
            OpError::BadOrder => f.write_str("not a permutation of the groups"),
            OpError::RevisionExhausted => f.write_str("revision counter exhausted"),
            OpError::Malformed(v) => write!(f, "malformed: {v}"),
            OpError::NoEffect(n) => write!(f, "no effect: {n:?}"),
        }
    }
}

impl std::error::Error for OpError {}
