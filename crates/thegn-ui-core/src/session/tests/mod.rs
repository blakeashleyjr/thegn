//! Tests for the session model. Helpers here; one file per concern.
//!
//! Every "like the host" expectation quotes the host code it was read from
//! (`crates/thegn-host/src/…:line`), and is kept in table form where several
//! cases share a rule, so the table can be lifted into the differential test
//! the migration lane adds inside `thegn-host` (see
//! [`migration`](crate::session::migration)).

use crate::center::{Branch, CenterTree, Dir};
use crate::geom::Rect;

use super::*;

mod effects;
mod fidelity;
mod ids;
mod invariants;
mod net;
mod ops;
mod persist_tests;
mod prop;
mod protocol;
mod rearrange;
mod view_tests;

pub(crate) fn slot() -> PaneSlot {
    PaneSlot::default()
}

/// A slot already attached to daemon session `session`.
pub(crate) fn live(session: &str) -> PaneSlot {
    PaneSlot {
        session: Some(session.into()),
        ..PaneSlot::default()
    }
}

/// Apply `op`, asserting success and that the model stays valid.
pub(crate) fn ok(m: &mut SessionModel, op: SessionOp) -> Effects {
    let fx = m.apply(&op).unwrap_or_else(|e| panic!("{op:?}: {e}"));
    assert_eq!(m.validate(), Ok(()), "after {op:?}");
    fx
}

/// Apply `op`, asserting rejection with the model and revision untouched.
pub(crate) fn err(m: &mut SessionModel, op: SessionOp) -> OpError {
    let before = m.clone();
    let e = m.apply(&op).expect_err("expected the op to be rejected");
    assert_eq!(*m, before, "an error must leave the model untouched");
    e
}

/// Apply `op`, asserting it was already satisfied: no effects, no change.
pub(crate) fn noop(m: &mut SessionModel, op: SessionOp) {
    let before = m.clone();
    assert_eq!(m.apply(&op), Ok(Effects::default()));
    assert_eq!(*m, before);
}

/// A session name no other helper-made pane has.
pub(crate) fn sess(m: &SessionModel) -> String {
    format!("s{}", m.next_pane_id())
}

/// Add a one-tab group (tab title "1", a live pane) and activate it.
pub(crate) fn add_group(
    m: &mut SessionModel,
    name: &str,
    kind: GroupKind,
) -> (GroupId, TabId, PaneId) {
    add_group_opts(m, name, kind, true)
}

pub(crate) fn add_group_opts(
    m: &mut SessionModel,
    name: &str,
    kind: GroupKind,
    activate: bool,
) -> (GroupId, TabId, PaneId) {
    let (g, t, p) = (m.next_group_id(), m.next_tab_id(), m.next_pane_id());
    let session = sess(m);
    ok(
        m,
        SessionOp::AddGroup {
            group: Group::new(
                g,
                name,
                kind,
                format!("/{name}"),
                Tab::single(t, "1", p, live(&session)),
            ),
            activate,
        },
    );
    (g, t, p)
}

/// Two groups: `app/home` (group 0, tab 0, pane 0) and `app/feat` (1, 1, 1).
/// The second is active.
pub(crate) fn two_groups() -> SessionModel {
    let mut m = SessionModel::new();
    add_group(&mut m, "app/home", GroupKind::Home);
    add_group(&mut m, "app/feat", GroupKind::Branch);
    m
}

pub(crate) fn split(m: &mut SessionModel, pane: PaneId, dir: Dir) -> PaneId {
    let new = m.next_pane_id();
    ok(
        m,
        SessionOp::SplitPane {
            pane,
            dir,
            new,
            slot: slot(),
        },
    );
    new
}

pub(crate) fn add_tab(m: &mut SessionModel, group: GroupId) -> (TabId, PaneId) {
    let (tab, pane) = (m.next_tab_id(), m.next_pane_id());
    let session = sess(m);
    ok(
        m,
        SessionOp::AddTab {
            group,
            tab,
            pane,
            title: None,
            slot: live(&session),
        },
    );
    (tab, pane)
}

pub(crate) fn close_tab(tab: TabId) -> SessionOp {
    SessionOp::CloseTab {
        tab,
        policy: ClosePolicy::Interactive,
    }
}

pub(crate) fn leaf(p: PaneId) -> CenterTree {
    CenterTree::Leaf(p)
}

pub(crate) fn stack(panes: &[PaneId], active: usize) -> CenterTree {
    CenterTree::Stack {
        panes: panes.to_vec(),
        active,
    }
}

pub(crate) fn row(children: Vec<CenterTree>) -> CenterTree {
    split_of(Dir::Row, children)
}

pub(crate) fn split_of(dir: Dir, children: Vec<CenterTree>) -> CenterTree {
    CenterTree::Split {
        dir,
        children: children
            .into_iter()
            .map(|child| Branch { weight: 1.0, child })
            .collect(),
    }
}

/// An `ApplyLayout` over `tree` with a default slot per leaf.
pub(crate) fn layout(tab: TabId, tree: CenterTree, focused: PaneId) -> SessionOp {
    let panes = tree.pane_ids().into_iter().map(|p| (p, slot())).collect();
    SessionOp::ApplyLayout {
        tab,
        tree,
        panes,
        focused,
    }
}

/// A group with a single tab holding exactly `tree`, ids from the model's
/// counters, no sessions: the way a test builds an arbitrary tree.
pub(crate) fn add_tree_group(
    m: &mut SessionModel,
    name: &str,
    tree: CenterTree,
    focused: PaneId,
) -> (GroupId, TabId) {
    let (g, t) = (m.next_group_id(), m.next_tab_id());
    let panes = tree.pane_ids().into_iter().map(|p| (p, slot())).collect();
    let tab = Tab {
        id: t,
        title: "1".into(),
        tree,
        focused,
        panes,
    };
    ok(
        m,
        SessionOp::AddGroup {
            group: Group::new(g, name, GroupKind::Branch, "/p", tab),
            activate: true,
        },
    );
    (g, t)
}

pub(crate) fn big() -> Rect {
    Rect::full(100, 40)
}

pub(crate) fn focus_of(m: &SessionModel) -> Focus {
    m.focus().expect("a focus")
}

/// The tab holding `pane`.
pub(crate) fn tab_of(m: &SessionModel, pane: PaneId) -> &Tab {
    m.pane(pane).expect("pane exists").1
}
