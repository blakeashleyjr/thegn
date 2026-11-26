//! Property tests: seeded random op sequences with coverage assertions, a
//! two-client convergence run, hostile models, and a log minimiser.
//!
//! A failure prints the seed and the (minimised) list of ops/events that
//! reproduces it. Ops are id-addressed and concrete, so a shortened log still
//! replays meaningfully.

use std::collections::{BTreeMap, BTreeSet};

use crate::center::{Branch, CenterTree, Dir, Grow, Move, PaneId, Side};

use super::net::Net;
use super::*;

// ------------------------------------------------------------------- rng

/// Discard a value on purpose: these calls are made only to see whether they
/// panic, and what they return is not the point.
fn sink<T>(_: T) {}

/// A small xorshift64* generator, so the tests are deterministic and need no
/// dependency.
pub(super) struct Rng(pub u64);

impl Rng {
    pub fn seeded(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    pub fn chance(&mut self, one_in: u64) -> bool {
        self.below(one_in) == 0
    }
    pub fn pick<T: Copy>(&mut self, items: &[T]) -> Option<T> {
        (!items.is_empty()).then(|| items[self.below(items.len() as u64) as usize])
    }
}

// ------------------------------------------------------------- minimiser

/// Delta-debug `items`: drop chunks (halves, then quarters, … then single
/// items) while `fails` stays true. Returns a log that still fails and from
/// which no single item can be removed.
pub(super) fn minimise<T: Clone>(items: Vec<T>, fails: &dyn Fn(&[T]) -> bool) -> Vec<T> {
    let mut items = items;
    let mut chunk = items.len().div_ceil(2).max(1);
    loop {
        let mut start = 0;
        let mut shrunk = false;
        while start < items.len() {
            let end = (start + chunk).min(items.len());
            let mut candidate = items[..start].to_vec();
            candidate.extend_from_slice(&items[end..]);
            if fails(&candidate) {
                items = candidate;
                shrunk = true;
            } else {
                start = end;
            }
        }
        if chunk == 1 && !shrunk {
            return items;
        }
        if !shrunk || chunk > 1 {
            chunk = (chunk / 2).max(1);
        }
    }
}

#[test]
fn the_minimiser_finds_a_minimal_failing_log() {
    // Fails when it contains both a 7 and a later 9.
    let fails = |xs: &[u32]| {
        xs.iter()
            .position(|x| *x == 7)
            .is_some_and(|i| xs[i..].contains(&9))
    };
    let log: Vec<u32> = (0..60)
        .collect::<Vec<_>>()
        .into_iter()
        .chain([7, 3, 4, 9, 1])
        .collect();
    assert!(fails(&log));
    assert_eq!(minimise(log, &fails), vec![7, 9]);
    // Already minimal, and a single-item log, are fixed points.
    assert_eq!(minimise(vec![7, 9], &fails), vec![7, 9]);
    assert_eq!(minimise(vec![5], &|xs: &[u32]| !xs.is_empty()), vec![5]);
    assert_eq!(
        minimise(Vec::<u32>::new(), &|_: &[u32]| true),
        Vec::<u32>::new()
    );
}

// ----------------------------------------------------------- statistics

pub(super) fn error_name(e: &OpError) -> &'static str {
    match e {
        OpError::UnknownGroup(_) => "unknown_group",
        OpError::UnknownTab(_) => "unknown_tab",
        OpError::UnknownPane(_) => "unknown_pane",
        OpError::IdNotFresh { .. } => "id_not_fresh",
        OpError::ReservedId { .. } => "reserved_id",
        OpError::DuplicateGroupName(_) => "duplicate_group_name",
        OpError::LastPane { .. } => "last_pane",
        OpError::LastTab { .. } => "last_tab",
        OpError::PaneLimit { .. } => "pane_limit",
        OpError::NotSplittable(_) => "not_splittable",
        OpError::NotRemovable(_) => "not_removable",
        OpError::CrossTab { .. } => "cross_tab",
        OpError::NoActiveTab => "no_active_tab",
        OpError::EmptyTitle => "empty_title",
        OpError::TextTooLong => "text_too_long",
        OpError::UnresolvedId { .. } => "unresolved_id",
        OpError::IdSpaceExhausted(_) => "id_space_exhausted",
        OpError::NotLocalId { .. } => "not_local_id",
        OpError::UnknownLocalId(_) => "unknown_local_id",
        OpError::LocalIdReused(_) => "local_id_reused",
        OpError::TooManyLocalIds => "too_many_local_ids",
        OpError::SessionInUse(_) => "session_in_use",
        OpError::SessionConflict(_) => "session_conflict",
        OpError::DrawerOccupantConflict(_) => "drawer_occupant_conflict",
        OpError::AuthorityOnly => "authority_only",
        OpError::TabLimit { .. } => "tab_limit",
        OpError::GroupLimit => "group_limit",
        OpError::BadOrder => "bad_order",
        OpError::RevisionExhausted => "revision_exhausted",
        OpError::Malformed(_) => "malformed",
        OpError::NoEffect(NoEffect::SamePane) => "no_effect_same_pane",
        OpError::NoEffect(NoEffect::AtLimit) => "no_effect_at_limit",
        OpError::NoEffect(NoEffect::NoTarget) => "no_effect_no_target",
        OpError::NoEffect(NoEffect::NotRearrangeable) => "no_effect_not_rearrangeable",
    }
}

/// What a run exercised: asserted on afterwards, so a generator change cannot
/// silently stop covering something.
#[derive(Default, Debug)]
pub(super) struct Stats {
    pub applied: BTreeMap<&'static str, usize>,
    pub unchanged: BTreeMap<&'static str, usize>,
    pub errors: BTreeMap<&'static str, usize>,
    /// Structural situations seen in a model after an op.
    pub shapes: BTreeMap<&'static str, usize>,
}

impl Stats {
    fn merge(&mut self, other: Stats) {
        for (mine, theirs) in [
            (&mut self.applied, other.applied),
            (&mut self.unchanged, other.unchanged),
            (&mut self.errors, other.errors),
            (&mut self.shapes, other.shapes),
        ] {
            for (k, v) in theirs {
                *mine.entry(k).or_default() += v;
            }
        }
    }
}

fn tree_depth(t: &CenterTree) -> usize {
    match t {
        CenterTree::Split { children, .. } => {
            1 + children
                .iter()
                .map(|b| tree_depth(&b.child))
                .max()
                .unwrap_or(0)
        }
        _ => 0,
    }
}

fn note_shapes(m: &SessionModel, stats: &mut Stats) {
    let mut note = |k: &'static str| *stats.shapes.entry(k).or_default() += 1;
    for g in &m.groups {
        for t in &g.tabs {
            fn walk(t: &CenterTree, in_split: bool, out: &mut Vec<&'static str>) {
                match t {
                    CenterTree::Stack { panes, .. } if in_split => {
                        out.push("stack_in_split");
                        if panes.len() == 1 {
                            out.push("one_member_stack_in_split");
                        }
                    }
                    CenterTree::Stack { .. } => out.push("root_stack"),
                    CenterTree::Split { children, .. } => {
                        if children.iter().any(|b| (b.weight - 1.0).abs() > 1e-3) {
                            out.push("non_uniform_weights");
                        }
                        for b in children {
                            walk(&b.child, true, out);
                        }
                    }
                    CenterTree::Leaf(_) => {}
                }
            }
            let mut found = Vec::new();
            walk(&t.tree, false, &mut found);
            for k in found {
                note(k);
            }
            if tree_depth(&t.tree) >= 3 {
                note("depth_3_plus");
            }
            if t.panes.len() >= MAX_PANES_PER_TAB {
                note("tab_at_pane_limit");
            }
        }
    }
    if m.groups.iter().any(|g| g.creating) {
        note("creating_group");
    }
    if m.workspace_active.len() > 1 {
        note("several_workspaces");
    }
}

// ----------------------------------------------------------- generators

const SESSIONS: [&str; 6] = ["sa", "sb", "sc", "sd", "se", "sf"];

fn bogus(rng: &mut Rng) -> u32 {
    rng.below(60) as u32
}

fn random_slot(rng: &mut Rng) -> PaneSlot {
    PaneSlot {
        session: rng
            .chance(7)
            .then(|| SESSIONS[rng.below(6) as usize].to_string()),
        tool: rng.chance(9).then(|| "lazygit".to_string()),
        startup_input: rng.chance(9).then(|| "ls".to_string()),
        title: rng.chance(9).then(|| "t".to_string()),
        ..PaneSlot::default()
    }
}

/// A random tree over exactly `leaves`: nested splits and stacks with varied
/// weights, one-member stacks, and (rarely) a stack `active` out of range.
fn random_tree(rng: &mut Rng, leaves: &[PaneId], depth: usize) -> CenterTree {
    if leaves.len() == 1 {
        return if rng.chance(6) {
            CenterTree::Stack {
                panes: leaves.to_vec(),
                active: 0,
            }
        } else {
            CenterTree::Leaf(leaves[0])
        };
    }
    if depth >= 5 || rng.chance(4) {
        let active = if rng.chance(25) {
            leaves.len()
        } else {
            rng.below(leaves.len() as u64) as usize
        };
        return CenterTree::Stack {
            panes: leaves.to_vec(),
            active,
        };
    }
    let parts = 2 + rng.below(2.min(leaves.len() as u64 - 1)) as usize;
    let mut chunks: Vec<Vec<PaneId>> = vec![Vec::new(); parts];
    for (i, l) in leaves.iter().enumerate() {
        // Every chunk gets at least one leaf, the rest land at random.
        let slot = if i < parts {
            i
        } else {
            rng.below(parts as u64) as usize
        };
        chunks[slot].push(*l);
    }
    CenterTree::Split {
        dir: if rng.chance(2) { Dir::Row } else { Dir::Col },
        children: chunks
            .iter()
            .map(|c| Branch {
                weight: [0.5, 1.0, 1.0, 2.0, 3.0][rng.below(5) as usize],
                child: random_tree(rng, c, depth + 1),
            })
            .collect(),
    }
}

fn ids(m: &SessionModel) -> (Vec<GroupId>, Vec<TabId>, Vec<PaneId>) {
    let groups = m.groups.iter().map(|g| g.id).collect();
    let tabs = m
        .groups
        .iter()
        .flat_map(|g| g.tabs.iter().map(|t| t.id))
        .collect();
    let panes = m
        .groups
        .iter()
        .flat_map(|g| g.tabs.iter().flat_map(|t| t.panes.keys().copied()))
        .collect();
    (groups, tabs, panes)
}

/// A random group: 1-3 tabs of 1-4 panes, ids consecutive from the counters.
fn random_group(rng: &mut Rng, id: GroupId, mint: &mut impl FnMut(IdKind) -> u32) -> Group {
    let name = if rng.chance(30) {
        String::new()
    } else {
        format!("g{}", rng.below(7))
    };
    let mut tabs = Vec::new();
    for _ in 0..=rng.below(2) {
        let n = 1 + rng.below(4) as usize;
        let leaves: Vec<PaneId> = (0..n).map(|_| mint(IdKind::Pane)).collect();
        let tab = mint(IdKind::Tab);
        let slots: BTreeMap<PaneId, PaneSlot> =
            leaves.iter().map(|p| (*p, random_slot(rng))).collect();
        let tree = random_tree(rng, &leaves, 0);
        tabs.push(Tab {
            id: tab,
            title: (tabs.len() + 1).to_string(),
            tree,
            focused: leaves[rng.below(n as u64) as usize],
            panes: slots,
        });
    }
    let first = tabs.remove(0);
    let mut g = Group::new(id, name, GroupKind::Branch, "/p", first);
    g.tabs.extend(tabs);
    g.workspace = ["", "w1", "w2"][rng.below(3) as usize].into();
    g.creating = rng.chance(8);
    g.active_tab = rng.below(g.tabs.len() as u64) as usize;
    g
}

/// A random op, usually well formed against `m` (with sequential new ids),
/// sometimes naming ids that do not exist, are stale, reserved or skipped.
pub(super) fn gen_op(rng: &mut Rng, m: &SessionModel, prev: Option<&SessionOp>) -> SessionOp {
    // A resize is usually a burst (key repeat, a border drag), which is how a
    // run reaches the minimum share (`AtLimit`).
    if let Some(op @ SessionOp::ResizePane { .. }) = prev
        && rng.below(100) < 85
    {
        return op.clone();
    }
    let (groups, tabs, panes) = ids(m);
    let group = |rng: &mut Rng| {
        rng.pick(&groups)
            .filter(|_| rng.below(12) > 0)
            .unwrap_or_else(|| bogus(rng))
    };
    let tab = |rng: &mut Rng| {
        rng.pick(&tabs)
            .filter(|_| rng.below(12) > 0)
            .unwrap_or_else(|| bogus(rng))
    };
    let pane = |rng: &mut Rng| {
        rng.pick(&panes)
            .filter(|_| rng.below(12) > 0)
            .unwrap_or_else(|| bogus(rng))
    };
    // A counter-driven id, occasionally stale, skipped, reserved or a placeholder.
    let new_id = |rng: &mut Rng, next: u32| match rng.below(20) {
        0 => rng.below(8) as u32,
        1 => u32::MAX,
        2 => LOCAL_ID_BASE + rng.below(5) as u32,
        3 => next.saturating_add(2),
        _ => next,
    };
    if m.groups.is_empty() || rng.chance(40) && m.groups.len() < 4 {
        let mut next = (m.next_group, m.next_tab, m.next_pane);
        let mut mint = |k: IdKind| {
            let n = match k {
                IdKind::Group => &mut next.0,
                IdKind::Tab => &mut next.1,
                IdKind::Pane => &mut next.2,
            };
            let id = *n;
            *n = n.saturating_add(1);
            id
        };
        let id = m.next_group;
        let gid = new_id(rng, id);
        let g = random_group(rng, gid, &mut mint);
        return SessionOp::AddGroup {
            group: g,
            activate: rng.chance(2),
        };
    }
    let dirs = [Move::Left, Move::Right, Move::Up, Move::Down];
    let weights: [(u64, u8); 27] = [
        (3, 0),
        (5, 1),
        (16, 2),
        (8, 3),
        (2, 4),
        (4, 5),
        (2, 6),
        (5, 7),
        (6, 8),
        (8, 9),
        (6, 10),
        (6, 11),
        (3, 12),
        (3, 13),
        (2, 14),
        (2, 15),
        (2, 16),
        (2, 17),
        (2, 18),
        (5, 19),
        (3, 20),
        (3, 21),
        (2, 22),
        (9, 23),
        (4, 24),
        (3, 25),
        (4, 26),
    ];
    let total: u64 = weights.iter().map(|w| w.0).sum();
    let mut roll = rng.below(total);
    let kind = weights
        .iter()
        .find(|(w, _)| {
            if roll < *w {
                true
            } else {
                roll -= *w;
                false
            }
        })
        .map_or(2, |(_, k)| *k);
    match kind {
        0 => {
            let mut next = (m.next_group, m.next_tab, m.next_pane);
            let mut mint = |k: IdKind| {
                let n = match k {
                    IdKind::Group => &mut next.0,
                    IdKind::Tab => &mut next.1,
                    IdKind::Pane => &mut next.2,
                };
                let id = *n;
                *n = n.saturating_add(1);
                id
            };
            let gid = new_id(rng, m.next_group);
            SessionOp::AddGroup {
                group: random_group(rng, gid, &mut mint),
                activate: rng.chance(2),
            }
        }
        1 => SessionOp::AddTab {
            group: group(rng),
            tab: new_id(rng, m.next_tab),
            pane: new_id(rng, m.next_pane),
            title: rng
                .chance(5)
                .then(|| ["", "x", "7"][rng.below(3) as usize].to_string()),
            slot: random_slot(rng),
        },
        2 => SessionOp::SplitPane {
            pane: pane(rng),
            dir: if rng.chance(2) { Dir::Row } else { Dir::Col },
            new: new_id(rng, m.next_pane),
            slot: random_slot(rng),
        },
        3 => SessionOp::ClosePane { pane: pane(rng) },
        4 => SessionOp::DetachPane { pane: pane(rng) },
        5 => SessionOp::CloseTab {
            tab: tab(rng),
            policy: if rng.chance(2) {
                ClosePolicy::Interactive
            } else {
                ClosePolicy::Exited
            },
        },
        6 => SessionOp::CloseGroup {
            group: group(rng),
            mode: if rng.chance(2) {
                ReleaseMode::Kill
            } else {
                ReleaseMode::Detach
            },
        },
        7 => SessionOp::FocusPane { pane: pane(rng) },
        8 => SessionOp::ActivateStackMember { pane: pane(rng) },
        9 => SessionOp::ResizePane {
            pane: pane(rng),
            dir: dirs[rng.below(4) as usize],
            drag: rng.chance(2),
        },
        10 => SessionOp::SwapPanes {
            a: pane(rng),
            b: pane(rng),
        },
        11 => SessionOp::AnchorPane {
            dragged: pane(rng),
            target: pane(rng),
            side: [Side::Left, Side::Right, Side::Top, Side::Bottom][rng.below(4) as usize],
        },
        12 => SessionOp::SelectTab {
            group: group(rng),
            tab: tab(rng),
        },
        13 => SessionOp::ActivateGroup { group: group(rng) },
        14 => SessionOp::RenameTab {
            tab: tab(rng),
            title: ["", "a", "b"][rng.below(3) as usize].into(),
        },
        15 => SessionOp::RenamePane {
            pane: pane(rng),
            title: [None, Some(""), Some("a"), Some("b")][rng.below(4) as usize].map(str::to_owned),
        },
        16 => SessionOp::RenameGroup {
            group: group(rng),
            name: ["", "g1", "g2", "zz"][rng.below(4) as usize].into(),
            path: rng.chance(2).then(|| "/q".to_string()),
        },
        17 => {
            let mut order = groups.clone();
            for i in (1..order.len()).rev() {
                order.swap(i, rng.below(i as u64 + 1) as usize);
            }
            if rng.chance(8) {
                order.pop();
            }
            SessionOp::ReorderGroups { order }
        }
        18 => SessionOp::SetGroupCreating {
            group: group(rng),
            creating: rng.chance(2),
        },
        19 => SessionOp::SetPaneSession {
            pane: pane(rng),
            session: SESSIONS[rng.below(6) as usize].to_string(),
        },
        20 => SessionOp::RespawnPane { pane: pane(rng) },
        21 => SessionOp::SetDrawer {
            group: group(rng),
            open: rng.chance(2),
            occupant: rng
                .chance(3)
                .then(|| ["files", "tool:yazi"][rng.below(2) as usize].into()),
        },
        22 => {
            let selected_group = rng.pick(&groups).expect("non-empty model has a group");
            let drawer = &m
                .groups
                .iter()
                .find(|g| g.id == selected_group)
                .expect("selected group comes from the model")
                .drawer;
            let occupant = drawer.occupant.clone();
            let selection_generation = drawer.selection_generation;
            let session_generation = drawer.session_generation;
            let expected_session = drawer.session.clone();
            let session = if expected_session.is_some() {
                None
            } else {
                Some(format!("drawer-prop-{}", rng.next()))
            };

            // Most generated updates are valid against the selected slot and
            // change its session, keeping applied-op coverage meaningful.
            // The remaining updates make exactly one guard stale at a time.
            match rng.below(5) {
                0 => SessionOp::SetDrawerSession {
                    group: selected_group,
                    expected_worktree: None,
                    occupant: match occupant.as_deref() {
                        Some("files") => Some("tool:yazi".into()),
                        Some(_) | None => Some("files".into()),
                    },
                    selection_generation,
                    session_generation,
                    expected_session,
                    session,
                },
                1 => SessionOp::SetDrawerSession {
                    group: selected_group,
                    expected_worktree: None,
                    occupant,
                    selection_generation: selection_generation.wrapping_add(1),
                    session_generation,
                    expected_session,
                    session,
                },
                2 => SessionOp::SetDrawerSession {
                    group: selected_group,
                    expected_worktree: None,
                    occupant,
                    selection_generation,
                    session_generation,
                    expected_session: match expected_session {
                        Some(_) => None,
                        None => Some(format!("stale-drawer-{}", rng.next())),
                    },
                    session,
                },
                3 => SessionOp::SetDrawerSession {
                    group: selected_group,
                    expected_worktree: None,
                    occupant,
                    selection_generation,
                    session_generation: session_generation.wrapping_add(1),
                    expected_session,
                    session,
                },
                _ => SessionOp::SetDrawerSession {
                    group: selected_group,
                    expected_worktree: None,
                    occupant,
                    selection_generation,
                    session_generation,
                    expected_session,
                    session,
                },
            }
        }
        24 => {
            // Mostly a neighbour of the same group (a real reorder), now and
            // then the end, another group's tab, a closed or bogus one.
            let t = tab(rng);
            let mates: Vec<TabId> = m
                .tab(t)
                .map(|(g, _)| g.tabs.iter().map(|x| x.id).collect())
                .unwrap_or_default();
            let before = match rng.below(10) {
                0..=1 => None,
                2 => Some(tab(rng)),
                3 => Some(t),
                _ => rng.pick(&mates).or_else(|| Some(bogus(rng))),
            };
            SessionOp::MoveTab { tab: t, before }
        }
        25 => SessionOp::BreakPaneToTab {
            pane: pane(rng),
            tab: new_id(rng, m.next_tab),
        },
        26 => {
            // Usually a tab of the pane's own group, so it is applied often.
            let p = pane(rng);
            let mates: Vec<TabId> = m
                .pane(p)
                .map(|(g, _)| g.tabs.iter().map(|x| x.id).collect())
                .unwrap_or_default();
            let t = if rng.below(10) < 8 {
                rng.pick(&mates).unwrap_or_else(|| tab(rng))
            } else {
                tab(rng)
            };
            SessionOp::MovePaneToTab { pane: p, tab: t }
        }
        _ => {
            // A new layout over some of the tab's panes plus new ones; now and
            // then a big one past the pane limit, or a repeated leaf.
            let t = tab(rng);
            let mut leaves: Vec<PaneId> = m
                .tab(t)
                .map(|(_, tab)| {
                    tab.panes
                        .keys()
                        .copied()
                        .filter(|_| rng.chance(2))
                        .collect()
                })
                .unwrap_or_default();
            let extra = if rng.chance(10) {
                15 + rng.below(4)
            } else {
                rng.below(4)
            };
            for i in 0..extra {
                leaves.push(m.next_pane.saturating_add(i as u32));
            }
            if rng.chance(12) {
                leaves.push(leaves.first().copied().unwrap_or(0));
            }
            if leaves.is_empty() {
                leaves.push(m.next_pane);
            }
            let tree = random_tree(rng, &leaves, 0);
            let panes = leaves.iter().map(|p| (*p, random_slot(rng))).collect();
            let focused = if rng.chance(15) {
                bogus(rng)
            } else {
                leaves[rng.below(leaves.len() as u64) as usize]
            };
            SessionOp::ApplyLayout {
                tab: t,
                tree,
                panes,
                focused,
            }
        }
    }
}

// ------------------------------------------------------------ the checker

/// Applies a fixed op list, checking every law after every op. Deterministic,
/// so the same list fails the same way (which is what the minimiser needs).
struct Checker {
    m: SessionModel,
    follower: SessionModel,
    gone: BTreeSet<PaneId>,
    stats: Stats,
}

impl Checker {
    fn new() -> Checker {
        Checker {
            m: SessionModel::new(),
            follower: SessionModel::new(),
            gone: BTreeSet::new(),
            stats: Stats::default(),
        }
    }

    fn step(&mut self, step: usize, op: &SessionOp) -> Result<(), String> {
        let fail = |what: String| Err(format!("step {step}: {what}\n  op: {op:?}"));
        let before = self.m.clone();
        let live_before: BTreeSet<PaneId> = ids(&before).2.into_iter().collect();
        let sessions_before: BTreeMap<PaneId, Option<SessionId>> = before
            .groups
            .iter()
            .flat_map(|g| &g.tabs)
            .flat_map(|t| t.panes.iter().map(|(p, s)| (*p, s.session.clone())))
            .collect();

        let mut replay = before.clone();
        let replay_result = replay.apply(op);
        let result = self.m.apply_with_delta(op);
        if let Err(v) = self.m.validate() {
            return fail(format!("model invalid: {v:?}"));
        }
        if replay != self.m {
            return fail("apply is not deterministic".into());
        }
        if self.m.next_group < before.next_group
            || self.m.next_tab < before.next_tab
            || self.m.next_pane < before.next_pane
        {
            return fail("a counter went backwards".into());
        }
        match &result {
            Err(e) => {
                *self.stats.errors.entry(error_name(e)).or_default() += 1;
                if replay_result.as_ref().err() != Some(e) {
                    return fail("error is not deterministic".into());
                }
                if self.m != before {
                    return fail(format!("{e} mutated the model"));
                }
            }
            Ok((fx, delta)) => {
                if replay_result.as_ref() != Ok(fx) {
                    return fail("effects are not deterministic".into());
                }
                if fx.is_empty() {
                    *self.stats.unchanged.entry(op.name()).or_default() += 1;
                    if self.m != before || delta.is_some() {
                        return fail("empty effects but the model changed".into());
                    }
                } else {
                    *self.stats.applied.entry(op.name()).or_default() += 1;
                    if self.m == before {
                        return fail("effects but the model is unchanged".into());
                    }
                    if self.m.rev != before.rev + 1 {
                        return fail("the revision did not move by one".into());
                    }
                    let Some(delta) = delta else {
                        return fail("a changing op has no delta".into());
                    };
                    match self.follower.apply_delta(delta) {
                        Ok(view) if view == fx.view => {}
                        Ok(_) => return fail("the follower saw different view effects".into()),
                        Err(e) => return fail(format!("follower could not take the delta: {e}")),
                    }
                    if self.follower != self.m {
                        return fail("follower diverged".into());
                    }
                }
                let live_after: BTreeSet<PaneId> = ids(&self.m).2.into_iter().collect();
                // Every pane that left the model left through exactly one
                // Release carrying its session; none that stayed was released.
                // (A respawn releases the dead session of a pane that stays.)
                let respawn_target = match op {
                    SessionOp::RespawnPane { pane } => Some(*pane),
                    _ => None,
                };
                let released: Vec<PaneId> = fx
                    .released()
                    .into_iter()
                    .filter(|p| Some(*p) != respawn_target)
                    .collect();
                let left: BTreeSet<PaneId> = live_before.difference(&live_after).copied().collect();
                if released.iter().copied().collect::<BTreeSet<_>>() != left
                    || released.len() != left.len()
                {
                    return fail(format!(
                        "released {released:?} but panes {left:?} left the model"
                    ));
                }
                for e in &fx.authority {
                    if let AuthorityEffect::Release { pane, session, .. } = e
                        && sessions_before.get(pane) != Some(session)
                    {
                        return fail(format!(
                            "release of {pane} carries the wrong session {session:?}"
                        ));
                    }
                }
                // A session is only ever dropped through a release, a respawn or
                // being replaced by SetPaneSession's first attach.
                for (pane, old) in &sessions_before {
                    if let (Some(old), Some((_, t))) = (old, self.m.pane(*pane))
                        && t.panes.get(pane).and_then(|s| s.session.as_ref()) != Some(old)
                        && !matches!(op, SessionOp::RespawnPane { .. })
                    {
                        return fail(format!("pane {pane} lost session {old} without a release"));
                    }
                }
                let plan: BTreeSet<PaneId> =
                    self.m.materialize_plan().iter().map(|t| t.pane).collect();
                let respawned = match op {
                    SessionOp::RespawnPane { pane } => Some(*pane),
                    _ => None,
                };
                for p in fx.spawned() {
                    if !live_after.contains(&p) || (!plan.contains(&p) && Some(p) != respawned) {
                        return fail(format!("spawn for pane {p}, which is not materializable"));
                    }
                }
                let focus_moved = before.focus() != self.m.focus();
                let focus_effect = fx
                    .view
                    .iter()
                    .any(|e| matches!(e, ViewEffect::FocusChanged { .. }));
                if focus_moved != focus_effect {
                    return fail("FocusChanged does not match the focus".into());
                }
            }
        }
        let live_now: BTreeSet<PaneId> = ids(&self.m).2.into_iter().collect();
        if !live_now.is_disjoint(&self.gone) {
            return fail("a closed pane id was reused".into());
        }
        self.gone.extend(live_before.difference(&live_now).copied());
        if step.is_multiple_of(17) {
            let json = serde_json::to_string(op).map_err(|e| e.to_string())?;
            if serde_json::from_str::<SessionOp>(&json).map_err(|e| e.to_string())? != *op {
                return fail("op does not round-trip".into());
            }
            let json = serde_json::to_string(&self.m).map_err(|e| e.to_string())?;
            if serde_json::from_str::<SessionModel>(&json).map_err(|e| e.to_string())? != self.m {
                return fail("model does not round-trip".into());
            }
        }
        // Views reconcile to something live, following or not.
        for follow in [true, false] {
            let mut view = ClientView {
                group: Some(step as u32 % 6),
                tab: Some(step as u32 % 5),
                pane: Some(step as u32 % 7),
                follow,
                ..ClientView::default()
            };
            reconcile(&self.m, &mut view);
            match (view.group, view.tab, view.pane) {
                (Some(g), Some(t), Some(p)) => {
                    if self.m.group(g).is_none()
                        || !self.m.tab(t).is_some_and(|(_, tab)| tab.has_pane(p))
                    {
                        return fail(format!("reconcile left a dead view {view:?}"));
                    }
                }
                (None, None, None) if self.m.groups.is_empty() => {}
                other => return fail(format!("partial view {other:?}")),
            }
        }
        // `activate_group` never leaves per-workspace memory pointing nowhere.
        note_shapes(&self.m, &mut self.stats);
        Ok(())
    }
}

/// Run `ops` from an empty model; the first failure.
fn check_ops(ops: &[SessionOp]) -> Result<Stats, String> {
    let mut c = Checker::new();
    for (i, op) in ops.iter().enumerate() {
        c.step(i, op)?;
    }
    Ok(c.stats)
}

/// Generate and check one seed's ops as it goes; on failure, the ops so far.
fn run_seed(seed: u64, steps: usize) -> Result<Stats, (Vec<SessionOp>, String)> {
    let mut rng = Rng::seeded(seed);
    let mut c = Checker::new();
    let mut ops = Vec::new();
    for i in 0..steps {
        let op = gen_op(&mut rng, &c.m, ops.last());
        ops.push(op);
        if let Err(e) = c.step(i, &ops[i]) {
            return Err((ops, e));
        }
    }
    Ok(c.stats)
}

fn report_failure(seed: u64, ops: Vec<SessionOp>, message: String) -> ! {
    let minimal = minimise(ops, &|log: &[SessionOp]| check_ops(log).is_err());
    let why = check_ops(&minimal).err().unwrap_or(message);
    let log: String = minimal.iter().map(|o| format!("    {o:?}\n")).collect();
    panic!(
        "seed {seed} failed: {why}\nminimal op log ({} ops):\n{log}",
        minimal.len()
    );
}

#[test]
fn random_op_sequences_keep_the_model_valid_and_cover_everything() {
    let mut total = Stats::default();
    for seed in 0..160u64 {
        match run_seed(seed, 260) {
            Ok(s) => total.merge(s),
            Err((ops, message)) => report_failure(seed, ops, message),
        }
    }
    let applied: usize = total.applied.values().sum();
    let rejected: usize = total.errors.values().sum();
    assert!(applied > 8000, "only {applied} ops applied");
    assert!(rejected > 4000, "only {rejected} ops rejected");
    // Every op kind changed the model many times.
    for op in [
        "add_tab",
        "close_tab",
        "close_pane",
        "detach_pane",
        "split_pane",
        "focus_pane",
        "activate_stack_member",
        "resize_pane",
        "swap_panes",
        "anchor_pane",
        "select_tab",
        "activate_group",
        "add_group",
        "close_group",
        "rename_tab",
        "rename_pane",
        "rename_group",
        "reorder_groups",
        "set_group_creating",
        "set_drawer",
        "set_drawer_session",
        "set_pane_session",
        "respawn_pane",
        "apply_layout",
        "move_tab",
        "break_pane_to_tab",
        "move_pane_to_tab",
    ] {
        let n = total.applied.get(op).copied().unwrap_or(0);
        assert!(n >= 25, "{op} applied only {n} times: {:?}", total.applied);
    }
    // Every error the authority-side reducer can raise from this generator was raised.
    for e in [
        "unknown_group",
        "unknown_tab",
        "unknown_pane",
        "id_not_fresh",
        "reserved_id",
        "unresolved_id",
        "duplicate_group_name",
        "last_pane",
        "last_tab",
        "pane_limit",
        "not_splittable",
        "cross_tab",
        "empty_title",
        "malformed",
        "session_in_use",
        "session_conflict",
        "bad_order",
        "no_effect_same_pane",
        "no_effect_at_limit",
        "no_effect_no_target",
        "no_effect_not_rearrangeable",
    ] {
        let n = total.errors.get(e).copied().unwrap_or(0);
        assert!(
            n >= 5,
            "error {e} raised only {n} times: {:?}",
            total.errors
        );
    }
    // Shapes the reducer's trickiest paths depend on: the review found the old
    // generator never produced a nested one-member stack, non-uniform weights
    // or deep nesting.
    for shape in [
        "stack_in_split",
        "one_member_stack_in_split",
        "root_stack",
        "non_uniform_weights",
        "depth_3_plus",
        "tab_at_pane_limit",
        "creating_group",
        "several_workspaces",
    ] {
        let n = total.shapes.get(shape).copied().unwrap_or(0);
        assert!(
            n >= 25,
            "shape {shape} seen only {n} times: {:?}",
            total.shapes
        );
    }
}

// ------------------------------------------------- two-client convergence

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)] // an event log in a test: not worth boxing
enum Ev {
    Submit(ClientId, SessionOp),
    Serve(ClientId),
    Deliver(ClientId),
}

/// A client op against its own prediction, new ids minted as placeholders. It
/// may name pane placeholders that are still in flight.
fn gen_client_op(rng: &mut Rng, r: &mut Replica) -> SessionOp {
    let (groups, tabs, panes) = ids(r.model());
    let group = rng.pick(&groups).unwrap_or(0);
    let tab = rng.pick(&tabs).unwrap_or(0);
    let pane = rng.pick(&panes).unwrap_or(0);
    let mint_pane = |r: &mut Replica| r.mint_pane().unwrap_or(0);
    if groups.is_empty() || rng.chance(30) && groups.len() < 3 {
        let (g, t, p) = (
            r.mint_group().unwrap_or(0),
            r.mint_tab().unwrap_or(0),
            mint_pane(r),
        );
        let mut grp = Group::new(
            g,
            format!("g{}", rng.below(5)),
            GroupKind::Branch,
            "/p",
            Tab::single(t, "1", p, PaneSlot::default()),
        );
        grp.workspace = ["", "w1"][rng.below(2) as usize].into();
        return SessionOp::AddGroup {
            group: grp,
            activate: rng.chance(2),
        };
    }
    match rng.below(23) {
        0 => SessionOp::AddTab {
            group,
            tab: r.mint_tab().unwrap_or(0),
            pane: mint_pane(r),
            title: None,
            slot: PaneSlot::default(),
        },
        1..=5 => SessionOp::SplitPane {
            pane,
            dir: if rng.chance(2) { Dir::Row } else { Dir::Col },
            new: mint_pane(r),
            slot: PaneSlot::default(),
        },
        6 => SessionOp::ClosePane { pane },
        7 => SessionOp::CloseTab {
            tab,
            policy: ClosePolicy::Interactive,
        },
        8 => SessionOp::CloseGroup {
            group,
            mode: ReleaseMode::Kill,
        },
        9 => SessionOp::FocusPane { pane },
        10 => SessionOp::ActivateStackMember { pane },
        11 => SessionOp::ResizePane {
            pane,
            dir: [Move::Left, Move::Right, Move::Up, Move::Down][rng.below(4) as usize],
            drag: rng.chance(2),
        },
        12 => SessionOp::SwapPanes {
            a: pane,
            b: rng.pick(&panes).unwrap_or(0),
        },
        13 => SessionOp::AnchorPane {
            dragged: pane,
            target: rng.pick(&panes).unwrap_or(0),
            side: Side::Right,
        },
        14 => SessionOp::SelectTab { group, tab },
        15 => SessionOp::ActivateGroup { group },
        16 => SessionOp::RenameTab {
            tab,
            title: format!("t{}", rng.below(4)),
        },
        17 => SessionOp::RenameGroup {
            group,
            name: format!("g{}", rng.below(5)),
            path: None,
        },
        18 => SessionOp::DetachPane { pane },
        20 => {
            let mates: Vec<TabId> = r
                .model()
                .tab(tab)
                .map(|(g, _)| g.tabs.iter().map(|x| x.id).collect())
                .unwrap_or_default();
            let before = if rng.chance(4) {
                None
            } else {
                rng.pick(&mates)
            };
            SessionOp::MoveTab { tab, before }
        }
        21 => SessionOp::BreakPaneToTab {
            pane,
            tab: r.mint_tab().unwrap_or(0),
        },
        22 => {
            let mates: Vec<TabId> = r
                .model()
                .pane(pane)
                .map(|(g, _)| g.tabs.iter().map(|x| x.id).collect())
                .unwrap_or_default();
            SessionOp::MovePaneToTab {
                pane,
                tab: rng.pick(&mates).unwrap_or(tab),
            }
        }
        _ => {
            let mut leaves: Vec<PaneId> = r
                .model()
                .tab(tab)
                .map(|(_, t)| t.panes.keys().copied().filter(|_| rng.chance(2)).collect())
                .unwrap_or_default();
            for _ in 0..rng.below(3) {
                leaves.push(mint_pane(r));
            }
            if leaves.is_empty() {
                leaves.push(mint_pane(r));
            }
            let tree = random_tree(rng, &leaves, 0);
            let panes = leaves.iter().map(|p| (*p, PaneSlot::default())).collect();
            SessionOp::ApplyLayout {
                tab,
                tree,
                panes,
                focused: leaves[0],
            }
        }
    }
}

struct NetRun {
    submitted: usize,
    rejected: usize,
    max_pending: usize,
}

/// Replay `events` on a fresh two-client network, then drain and require
/// convergence. Laws checked along the way: a prediction is always a valid
/// (placeholder-tolerant) model, and the confirmed model is always valid and
/// never ahead of the authority.
fn check_events(events: &[Ev]) -> Result<NetRun, String> {
    let mut seed_model = SessionModel::new();
    add_group(&mut seed_model, "base", GroupKind::Home);
    let mut net = Net::new(seed_model, &[1, 2]);
    let mut run = NetRun {
        submitted: 0,
        rejected: 0,
        max_pending: 0,
    };
    for (i, ev) in events.iter().enumerate() {
        match ev {
            Ev::Submit(c, op) => {
                if net.submit(*c, op.clone()).is_ok() {
                    run.submitted += 1;
                }
            }
            Ev::Serve(c) => {
                net.serve(*c);
            }
            Ev::Deliver(c) => {
                net.deliver(*c);
            }
        }
        for (c, r) in &net.clients {
            run.max_pending = run.max_pending.max(r.pending());
            if let Err(v) = r.model().validate_predicted() {
                return Err(format!(
                    "event {i} ({ev:?}): client {c} prediction invalid: {v:?}"
                ));
            }
            if let Err(v) = r.confirmed().validate() {
                return Err(format!(
                    "event {i} ({ev:?}): client {c} confirmed invalid: {v:?}"
                ));
            }
            if r.confirmed().rev > net.auth.rev {
                return Err(format!(
                    "event {i}: client {c} confirmed is ahead of the authority"
                ));
            }
        }
    }
    net.drain();
    run.rejected = net.rejected;
    net.converged()
        .map_err(|e| format!("after draining: {e}"))?;
    Ok(run)
}

fn gen_events(seed: u64, steps: usize) -> Vec<Ev> {
    let mut rng = Rng::seeded(seed ^ 0x00C0_FFEE);
    let mut seed_model = SessionModel::new();
    add_group(&mut seed_model, "base", GroupKind::Home);
    let mut net = Net::new(seed_model, &[1, 2]);
    let mut events = Vec::new();
    for _ in 0..steps {
        let c = 1 + rng.below(2);
        let ev = match rng.below(8) {
            0..=3 => {
                let op = gen_client_op(&mut rng, net.client(c));
                Ev::Submit(c, op)
            }
            4 | 5 => Ev::Serve(c),
            _ => Ev::Deliver(c),
        };
        // Drive the generating network so later ops see real predictions.
        match &ev {
            Ev::Submit(c, op) => {
                sink(net.submit(*c, op.clone()));
            }
            Ev::Serve(c) => {
                net.serve(*c);
            }
            Ev::Deliver(c) => {
                net.deliver(*c);
            }
        }
        events.push(ev);
    }
    events
}

#[test]
fn two_clients_with_interleaved_ops_converge() {
    let (mut submitted, mut rejected, mut max_pending) = (0, 0, 0);
    for seed in 0..120u64 {
        let events = gen_events(seed, 140);
        match check_events(&events) {
            Ok(run) => {
                submitted += run.submitted;
                rejected += run.rejected;
                max_pending = max_pending.max(run.max_pending);
            }
            Err(message) => {
                let minimal = minimise(events, &|log: &[Ev]| check_events(log).is_err());
                let why = check_events(&minimal).err().unwrap_or(message);
                let log: String = minimal.iter().map(|e| format!("    {e:?}\n")).collect();
                panic!(
                    "seed {seed} failed: {why}\nminimal event log ({} events):\n{log}",
                    minimal.len()
                );
            }
        }
    }
    assert!(submitted > 3000, "only {submitted} ops submitted");
    assert!(
        rejected > 50,
        "only {rejected} ops rejected: rollback is untested"
    );
    assert!(
        max_pending >= 3,
        "ops were never pipelined (max in flight {max_pending})"
    );
}

// ---------------------------------------------------------- hostile input

/// Models a hostile or corrupt snapshot could contain.
fn hostile_models() -> Vec<(&'static str, SessionModel)> {
    let mut out: Vec<(&'static str, SessionModel)> = Vec::new();
    let mut with = |name: &'static str, f: &dyn Fn(&mut SessionModel)| {
        let mut m = two_groups();
        add_tab(&mut m, 1);
        f(&mut m);
        out.push((name, m));
    };
    with("no tabs", &|m| m.groups[1].tabs.clear());
    with("active group huge", &|m| m.active_group = usize::MAX);
    with("active tab huge", &|m| m.groups[1].active_tab = usize::MAX);
    with("active tab near max", &|m| {
        m.groups[1].active_tab = usize::MAX - 1
    });
    with("counters at max", &|m| {
        m.next_group = u32::MAX;
        m.next_tab = u32::MAX;
        m.next_pane = u32::MAX;
    });
    with("counters at the placeholder base", &|m| {
        m.next_group = LOCAL_ID_BASE;
        m.next_tab = LOCAL_ID_BASE;
        m.next_pane = LOCAL_ID_BASE;
    });
    with("counters behind", &|m| m.next_pane = 0);
    with("rev at max", &|m| m.rev = u64::MAX);
    with("empty split", &|m| {
        m.groups[1].tabs[0].tree = CenterTree::Split {
            dir: Dir::Row,
            children: vec![],
        }
    });
    with("empty stack", &|m| {
        m.groups[1].tabs[0].tree = CenterTree::Stack {
            panes: vec![],
            active: 0,
        }
    });
    with("duplicate leaves", &|m| {
        m.groups[1].tabs[0].tree = row(vec![leaf(1), leaf(1)])
    });
    with("reserved leaf", &|m| {
        m.groups[1].tabs[0].tree = leaf(u32::MAX);
        m.groups[1].tabs[0].focused = u32::MAX;
    });
    with("focus off tree", &|m| m.groups[1].tabs[0].focused = 777);
    with("stack active out of range", &|m| {
        m.groups[1].tabs[0].tree = CenterTree::Stack {
            panes: vec![1],
            active: usize::MAX,
        }
    });
    with("same pane in two tabs", &|m| {
        m.groups[1].tabs[1].tree = leaf(1);
        m.groups[1].tabs[1].panes = BTreeMap::from([(1, PaneSlot::default())]);
        m.groups[1].tabs[1].focused = 1;
    });
    with("same session twice", &|m| {
        m.groups[1].tabs[1]
            .panes
            .values_mut()
            .for_each(|s| s.session = Some("s1".into()))
    });
    with("one child split", &|m| {
        m.groups[1].tabs[0].tree = CenterTree::Split {
            dir: Dir::Col,
            children: vec![Branch {
                weight: 1.0,
                child: leaf(1),
            }],
        }
    });
    with("nan and huge weights", &|m| {
        m.groups[1].tabs[0].tree = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: f32::NAN,
                    child: leaf(1),
                },
                Branch {
                    weight: f32::MAX,
                    child: leaf(900),
                },
            ],
        };
        m.groups[1].tabs[0].panes.insert(900, PaneSlot::default());
    });
    with("deeply nested", &|m| {
        let mut t = leaf(1);
        for i in 0..2000u32 {
            t = row(vec![t, leaf(10_000 + i)]);
        }
        m.groups[1].tabs[0].tree = t;
    });
    with("stale workspace memory", &|m| {
        m.workspace_active.insert("x".into(), 99);
    });
    out
}

#[test]
fn ops_on_an_invalid_model_never_panic() {
    // The module promise: an op applied to a model that was *not* valid (a
    // bad snapshot) can fail but never panics. Covers the review's missing
    // shapes: huge `active_*`, counters at the top of the id space, malformed
    // trees, duplicate panes and sessions, and every client-side helper.
    let mut rng = Rng::seeded(0xDEAD_BEEF);
    for (name, mut m) in hostile_models() {
        for step in 0..300 {
            let op = gen_op(&mut rng, &m, None);
            sink(m.apply(&op));
            // Every pure reader too.
            sink(m.validate());
            m.focus();
            m.materialize_plan();
            m.group_for_workspace("w1");
            let mut view = ClientView {
                follow: step % 2 == 0,
                ..ClientView::default()
            };
            reconcile(&m, &mut view);
            for nav in [
                Navigate::CycleTab { forward: true },
                Navigate::CycleTab { forward: false },
                Navigate::Group(1),
                Navigate::KeyboardPane(1),
            ] {
                view.navigate(&m, nav);
            }
            view.close_focused(&m);
            view.focus_move(&m, Move::Down, big());
        }
        // Adoption and resolution on a hostile model, with hostile input.
        let mut ids = ClientIds::new();
        let mut hostile_group = Group::new(
            0,
            format!("adopt-{name}"),
            GroupKind::Branch,
            "",
            Tab::single(0, "1", 0, PaneSlot::default()),
        );
        hostile_group.tabs[0].tree = row(vec![leaf(0), leaf(0)]);
        sink(m.adopt_group_op(hostile_group, true));
        sink(m.adopt_group_op(Group::default(), true));
        for op in [
            SessionOp::SplitPane {
                pane: 1,
                dir: Dir::Row,
                new: LOCAL_ID_BASE,
                slot: PaneSlot::default(),
            },
            SessionOp::FocusPane {
                pane: LOCAL_ID_BASE,
            },
            layout(
                0,
                row(vec![leaf(LOCAL_ID_BASE), leaf(u32::MAX)]),
                LOCAL_ID_BASE,
            ),
        ] {
            sink(ids.resolve(&m, &op));
            sink(m.apply_request(
                &mut ids,
                &OpRequest {
                    origin: OpOrigin { client: 1, seq: 1 },
                    base_rev: 0,
                    op,
                },
            ));
        }
    }
}

#[test]
fn zoom_helpers_survive_hostile_trees() {
    for (_, m) in hostile_models() {
        for g in &m.groups {
            for t in &g.tabs {
                // Tree walks over a tree that failed validation must not panic
                // either (they are what a client runs on a bad snapshot it has
                // not yet noticed is bad). Skip the one too deep to lay out.
                if TreeFault::of(&t.tree) == Some(TreeFault::TooDeep) {
                    continue;
                }
                for grow in [Grow::Tiled, Grow::Maximized] {
                    displayed_tree(t, grow, t.focused);
                    resolve_neighbor(t, grow, t.focused, Move::Down, big());
                }
                resolve_smart_split(t, t.focused, big());
            }
        }
    }
}

#[test]
fn a_known_good_log_passes_the_checker() {
    let ops = vec![
        SessionOp::AddGroup {
            group: Group::new(
                0,
                "g",
                GroupKind::Branch,
                "/g",
                Tab::single(0, "1", 0, PaneSlot::default()),
            ),
            activate: true,
        },
        SessionOp::SplitPane {
            pane: 0,
            dir: Dir::Row,
            new: 1,
            slot: PaneSlot::default(),
        },
        SessionOp::ClosePane { pane: 1 },
    ];
    let stats = check_ops(&ops).expect("passes");
    assert_eq!(stats.applied.len(), 3);
    assert!(Stats::default().applied.is_empty());
}
