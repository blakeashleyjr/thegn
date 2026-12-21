//! Host parity: each expected value below is read from the host code cited in
//! the comment (`crates/thegn-host/src/…`), not from this reducer's own idea of
//! the rule. Where an earlier reducer test asserted the wrong rule it was
//! fixed here.

use crate::center::{CenterTree, Grow, Move};

use super::*;

/// A group named `g` (id 0) whose tab titles are `titles`, with `active` the
/// active tab index. Tab ids are the indexes.
fn tabs_group(titles: &[&str], active: usize) -> SessionModel {
    let mut m = SessionModel::new();
    let mut group = Group::new(
        0,
        "g",
        GroupKind::Terminal,
        "",
        Tab::single(0, titles[0], 0, slot()),
    );
    for (i, t) in titles.iter().enumerate().skip(1) {
        let i = i as u32;
        group.tabs.push(Tab::single(i, *t, i, slot()));
    }
    group.active_tab = active;
    ok(
        &mut m,
        SessionOp::AddGroup {
            group,
            activate: true,
        },
    );
    m
}

fn titles(m: &SessionModel) -> Vec<String> {
    m.group(0)
        .unwrap()
        .tabs
        .iter()
        .map(|t| t.title.clone())
        .collect()
}

#[test]
fn d4_closing_a_tab_follows_the_host_rule_for_how_it_was_closed() {
    // (policy, titles, active index, closed tab index) -> (titles, active index)
    //
    // Exited background shell: `pty_drain.rs:1770-1777` and
    // `workspace_pool.rs:262-266` remove tab `ti` and only clamp `active_tab`:
    // no decrement when `ti < active`, no `renumber()`.
    //
    // Interactive close of the active tab: `session.rs:1135-1148`
    // `close_active_tab` removes it, clamps, then `g.renumber()`.
    //
    // The last row is the one case no host path reaches (a non-active tab
    // closed by hand): the reducer keeps the same tab active.
    type Case<'a> = (
        ClosePolicy,
        &'a [&'a str],
        usize,
        usize,
        &'a [&'a str],
        usize,
    );
    use ClosePolicy::{Exited, Interactive};
    let cases: &[Case] = &[
        // Review scenario 1: [main,2,3,4] active 2, the shell in "main" exits
        // -> [2,3,4] with active index 2, which is now tab "4".
        (Exited, &["main", "2", "3", "4"], 2, 0, &["2", "3", "4"], 2),
        // Review scenario 2: [main,2,3], the shell in "2" exits -> [main,3].
        (Exited, &["main", "2", "3"], 0, 1, &["main", "3"], 0),
        // An exited last tab that was active clamps.
        (Exited, &["main", "2", "3"], 2, 2, &["main", "2"], 1),
        // Interactive close of the active tab: renumbered chips, the next tab
        // slides into the slot.
        (
            Interactive,
            &["main", "2", "3", "4"],
            2,
            2,
            &["main", "2", "3"],
            2,
        ),
        // Interactive close of the active last tab: the new last.
        (
            Interactive,
            &["main", "2", "3", "4"],
            3,
            3,
            &["main", "2", "3"],
            2,
        ),
        // Extension (no host path): a tab before the active one keeps the
        // same tab active, and the digit chips renumber.
        (
            Interactive,
            &["main", "2", "3", "4"],
            2,
            0,
            &["1", "2", "3"],
            1,
        ),
    ];
    for (policy, start, active, closed, want_titles, want_active) in cases {
        let mut m = tabs_group(start, *active);
        let tab = m.group(0).unwrap().tabs[*closed].id;
        let before_active_tab = m.group(0).unwrap().tabs[*active].id;
        ok(
            &mut m,
            SessionOp::CloseTab {
                tab,
                policy: *policy,
            },
        );
        let g = m.group(0).unwrap();
        assert_eq!(
            (titles(&m), g.active_tab),
            (
                want_titles
                    .iter()
                    .map(|s| s.to_string())
                    .collect::<Vec<_>>(),
                *want_active
            ),
            "{policy:?} {start:?} active {active} close {closed}"
        );
        if closed < active && *policy == Interactive {
            assert_eq!(g.active().unwrap().id, before_active_tab);
        }
    }
}

#[test]
fn d5_add_group_activates_only_when_asked() {
    // `creating.rs:81-86`: a background worktree creation does `add_group`
    // then `switch_to(prev)` — the user stays put.
    // `session.rs:965-979` `apply_registered_adoption`: appends without
    // changing the active index.
    // `sidebar_activate.rs:165-166`: restoring a terminal activates it.
    for (activate, want_active) in [(false, 0usize), (true, 1)] {
        let mut m = SessionModel::new();
        add_group(&mut m, "app/home", GroupKind::Home);
        let before = m.rev;
        let fx = {
            let (g, t, p) = (m.next_group_id(), m.next_tab_id(), m.next_pane_id());
            ok(
                &mut m,
                SessionOp::AddGroup {
                    group: Group::new(
                        g,
                        "app/new",
                        GroupKind::Branch,
                        "/n",
                        Tab::single(t, "1", p, slot()),
                    ),
                    activate,
                },
            )
        };
        assert_eq!(m.active_group, want_active, "activate={activate}");
        // One op, one delta: no ActivateGroup follow-up and so no flicker.
        assert_eq!(m.rev, before + 1);
        assert_eq!(
            fx.view
                .iter()
                .any(|e| matches!(e, ViewEffect::FocusChanged { .. })),
            activate
        );
    }
}

#[test]
fn d6_swap_by_drag_does_not_move_focus() {
    // `run.rs:17542-17556`: the pane-lift commit calls
    // `tab.center.swap(dragged, t)` and leaves `focused_pane` alone; the lift
    // press `continue`s past focus dispatch (`run.rs:17761-17770`).
    let mut m = SessionModel::new();
    let (_, tab) = add_tree_group(&mut m, "g", row(vec![leaf(0), leaf(1), leaf(2)]), 0);
    ok(&mut m, SessionOp::SwapPanes { a: 1, b: 2 });
    let t = m.tab(tab).unwrap().1;
    assert_eq!(t.tree.pane_ids(), vec![0, 2, 1], "Row[1,2,3] -> Row[1,3,2]");
    assert_eq!(t.focused, 0, "focus stays on the first pane");
}

#[test]
fn d2_keyboard_focus_into_a_stack_expands_the_member() {
    // `pane_zoom.rs:281-291` `activate_stack_member` sets `focused_pane` AND
    // `center.activate_stack_member(pane)`, called from the keyboard route at
    // `run.rs:27585`. Start: Split[Stack{[a,b],active:0}, c], grown, focus c;
    // moving up walks the unit column onto b.
    let mut m = SessionModel::new();
    let (_, tab) = add_tree_group(&mut m, "g", row(vec![stack(&[0, 1], 0), leaf(2)]), 2);
    let mut view = ClientView::following();
    reconcile(&m, &mut view);
    view.set_grow(tab, Grow::Maximized);
    let op = view.focus_move(&m, Move::Up, big()).expect("a neighbour");
    assert_eq!(
        op,
        SessionOp::ActivateStackMember { pane: 1 },
        "keyboard focus must expand the member, not just focus it"
    );
    ok(&mut m, op);
    let t = m.tab(tab).unwrap().1;
    assert_eq!(t.focused, 1);
    assert_eq!(
        t.tree,
        row(vec![stack(&[0, 1], 1), leaf(2)]),
        "restoring tiled shows the pane that receives keystrokes"
    );

    // The old path: a bare FocusPane leaves the stack on pane 0 while input
    // goes to pane 1 (the bug the host comment names).
    let mut stale = SessionModel::new();
    add_tree_group(&mut stale, "g", row(vec![stack(&[0, 1], 0), leaf(2)]), 2);
    ok(&mut stale, SessionOp::FocusPane { pane: 1 });
    assert_eq!(
        stale.tab(0).unwrap().1.tree,
        row(vec![stack(&[0, 1], 0), leaf(2)])
    );
}

#[test]
fn p8_close_pane_may_leave_focus_on_a_collapsed_member_and_the_model_allows_it() {
    // `close.rs:43-48`: after remove, focus is simply the first pane in tree
    // order — even when that is a collapsed stack member. The host produces
    // this state, so `validate` must accept it.
    let mut m = SessionModel::new();
    let (_, tab) = add_tree_group(&mut m, "g", row(vec![stack(&[0, 1], 1), leaf(2)]), 2);
    ok(&mut m, SessionOp::ClosePane { pane: 2 });
    let t = m.tab(tab).unwrap().1;
    assert_eq!(t.focused, 0);
    assert_eq!(t.tree, stack(&[0, 1], 1), "pane 0 is focused but collapsed");
    assert_eq!(m.validate(), Ok(()));
}

#[test]
fn d9_a_dead_sole_pane_respawns_in_the_same_leaf() {
    // `pty_drain.rs:1609-1655` + `panes.rs:1660-1673`: the sole pane of a
    // non-terminal tab exits; a fresh shell takes its leaf and focus.
    let mut m = two_groups();
    let fx = ok(&mut m, SessionOp::RespawnPane { pane: 1 });
    assert_eq!(fx.spawned(), vec![1]);
    assert_eq!(tab_of(&m, 1).tree, CenterTree::Leaf(1));
    assert_eq!(focus_of(&m).pane, 1);
}

#[test]
fn d11_a_tree_the_host_wrote_is_kept_not_discarded() {
    // `session.rs:128-130`: `Tab::from_row` keeps whatever parses. A persisted
    // `Row[Leaf 4, Stack[]]` restores pane 4 beside a hole.
    let row_json = serde_json::to_string(&CenterTree::Split {
        dir: crate::center::Dir::Row,
        children: vec![
            crate::center::Branch {
                weight: 1.0,
                child: CenterTree::Leaf(4),
            },
            crate::center::Branch {
                weight: 1.0,
                child: CenterTree::Stack {
                    panes: vec![],
                    active: 0,
                },
            },
        ],
    })
    .unwrap();
    let r = Tab::from_persisted(
        0,
        0,
        &PersistedTab {
            pane_tree: row_json,
            focused_pane: 4,
            pane_sessions: r#"{"4":{"provider":"daemon","id":"local","session":"d-4"}}"#.into(),
            ..PersistedTab::default()
        },
    );
    assert!(r.repaired);
    assert_eq!(r.tab.tree, CenterTree::Leaf(4));
    assert_eq!(
        r.tab.panes[&4].session.as_deref(),
        Some("d-4"),
        "its session survives"
    );
}
