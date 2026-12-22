//! Tab and pane rearranging: `MoveTab`, `BreakPaneToTab`, `MovePaneToTab`.
//!
//! Ported from the host's own tests (`crates/thegn-host/src/session.rs`,
//! `move_active_tab_reorders_without_wrapping`, `move_tab_to_drags_a_tab_to_a_slot`,
//! `break_pane_to_tab_keeps_the_pane_id`,
//! `move_pane_to_adjacent_tab_keeps_the_pane_id`), with the host's pane ids
//! `1 2 3 4` renamed to the model's `0 1 2 3` (a model numbers from 0).

use crate::center::{CenterTree, Dir};

use super::*;

/// The host's `rearrange_session`, as a model: one group `app/home` with three
/// tabs titled "1 2 3" (ids 0 1 2). Tab 0 holds panes 0+1 split (focus 1), tab
/// 1 pane 2, tab 2 pane 3. Every pane is attached to a live session so a
/// release would show.
fn rearrange() -> SessionModel {
    let tab = |id: TabId, title: &str, tree: CenterTree, focused: PaneId| {
        let panes = tree
            .pane_ids()
            .into_iter()
            .map(|p| (p, live(&format!("s{p}"))))
            .collect();
        Tab {
            id,
            title: title.into(),
            tree,
            focused,
            panes,
        }
    };
    let mut group = Group::new(
        0,
        "app/home",
        GroupKind::Home,
        "/app",
        tab(0, "1", row(vec![leaf(0), leaf(1)]), 1),
    );
    group.tabs.push(tab(1, "2", leaf(2), 2));
    group.tabs.push(tab(2, "3", leaf(3), 3));
    let mut m = SessionModel::new();
    ok(
        &mut m,
        SessionOp::AddGroup {
            group,
            activate: true,
        },
    );
    m
}

fn tab_panes(m: &SessionModel) -> Vec<Vec<PaneId>> {
    m.group(0)
        .unwrap()
        .tabs
        .iter()
        .map(|t| t.tree.pane_ids())
        .collect()
}

fn tab_ids(m: &SessionModel) -> Vec<TabId> {
    m.group(0).unwrap().tabs.iter().map(|t| t.id).collect()
}

fn tab_titles(m: &SessionModel) -> Vec<String> {
    m.group(0)
        .unwrap()
        .tabs
        .iter()
        .map(|t| t.title.clone())
        .collect()
}

fn active_tab_id(m: &SessionModel) -> TabId {
    m.active_tab().unwrap().id
}

const NOW: AuthorityEffect = AuthorityEffect::PersistLayout {
    when: PersistWhen::Now,
};

// ---------------------------------------------------------------- MoveTab

/// `MoveTab` before `before` (the id of the tab it must end up in front of).
fn mv(tab: TabId, before: Option<TabId>) -> SessionOp {
    SessionOp::MoveTab { tab, before }
}

#[test]
fn move_tab_reorders_without_wrapping() {
    // `session.rs` `move_active_tab_reorders_without_wrapping`: the keyboard
    // move swaps the active tab with its neighbour, never wraps, keeps it
    // active, and the "1 2 3" chips keep reading by position.
    let mut m = rearrange();
    assert_eq!(active_tab_id(&m), 0);
    // Right: the client resolves "after my right neighbour (1)" to "before the
    // tab after that (2)".
    let fx = ok(&mut m, mv(0, Some(2)));
    assert_eq!(tab_ids(&m), vec![1, 0, 2]);
    assert_eq!(m.group(0).unwrap().active_tab, 1);
    assert_eq!(tab_panes(&m), vec![vec![2], vec![0, 1], vec![3]]);
    assert_eq!(fx.view, vec![ViewEffect::TabsChanged { group: 0 }]);
    assert_eq!(persist_of(&fx), vec![NOW]);
    assert!(fx.released().is_empty());

    // Past the last neighbour: the end.
    ok(&mut m, mv(0, None));
    assert_eq!(tab_panes(&m), vec![vec![2], vec![3], vec![0, 1]]);
    assert_eq!(m.group(0).unwrap().active_tab, 2);
    // No wrap past the right edge: the last tab at the end is where it is.
    noop(&mut m, mv(0, None));
    assert_eq!(tab_titles(&m), vec!["1", "2", "3"]);
}

#[test]
fn move_tab_to_a_slot_is_the_drag_reorder() {
    // `session.rs` `move_tab_to_drags_a_tab_to_a_slot`.
    let mut m = rearrange();
    // Already in front of tab 2: nothing to do.
    noop(&mut m, mv(1, Some(2)));
    noop(&mut m, mv(0, Some(1)));
    ok(&mut m, mv(0, None));
    assert_eq!(tab_panes(&m), vec![vec![2], vec![3], vec![0, 1]]);
    ok(&mut m, mv(0, Some(1)));
    assert_eq!(tab_panes(&m), vec![vec![0, 1], vec![2], vec![3]]);
}

#[test]
fn move_tab_refuses_a_stale_unknown_or_foreign_before() {
    let mut m = rearrange();
    assert_eq!(err(&mut m, mv(0, Some(99))), OpError::UnknownTab(99));
    assert_eq!(err(&mut m, mv(99, None)), OpError::UnknownTab(99));
    assert_eq!(
        err(&mut m, mv(0, Some(0))),
        OpError::NoEffect(NoEffect::NotRearrangeable),
        "in front of itself is not a place"
    );
    // Another group's tab is not a position in this group.
    let (_, other_tab, _) = add_group(&mut m, "app/feat", GroupKind::Branch);
    assert_eq!(
        err(&mut m, mv(0, Some(other_tab))),
        OpError::NoEffect(NoEffect::NotRearrangeable)
    );
    // A tab that has since been closed is unknown, not a silent end-move.
    ok(&mut m, close_tab(2));
    assert_eq!(err(&mut m, mv(0, Some(2))), OpError::UnknownTab(2));
}

#[test]
fn a_stale_move_means_the_same_thing_after_another_clients_reorder() {
    // Tabs [A,B,C,D] = [0,1,2,3]. Client X presses move-tab-left on C and
    // resolves it to "before B". Client Y's drag of D to the front lands first.
    // An index-addressed op would now send C two places; this one still puts
    // C directly in front of B.
    let mut m = rearrange();
    add_tab(&mut m, 0);
    assert_eq!(tab_ids(&m), vec![0, 1, 2, 3]);
    ok(&mut m, mv(3, Some(0)));
    assert_eq!(tab_ids(&m), vec![3, 0, 1, 2]);
    ok(&mut m, mv(2, Some(1)));
    assert_eq!(tab_ids(&m), vec![3, 0, 2, 1]);
    // A retry of X's op after yet another reorder is a no-op, not a revert.
    noop(&mut m, mv(2, Some(1)));
    assert_eq!(tab_ids(&m), vec![3, 0, 2, 1]);
    ok(&mut m, mv(0, None));
    assert_eq!(tab_ids(&m), vec![3, 2, 1, 0]);
    noop(&mut m, mv(2, Some(1)));
    assert_eq!(tab_ids(&m), vec![3, 2, 1, 0]);
}

#[test]
fn move_tab_never_changes_which_tab_is_active() {
    // The host's drag also makes the moved tab active (`move_tab_to`); here a
    // move never changes the active tab, so moving a background tab leaves
    // what the shared active pointer shows alone. (A client that wants the
    // dropped tab shown navigates to it itself; the GUI has no tab drag.)
    let mut m = rearrange();
    assert_eq!(active_tab_id(&m), 0);
    ok(&mut m, mv(2, Some(0)));
    assert_eq!(tab_ids(&m), vec![2, 0, 1]);
    assert_eq!(active_tab_id(&m), 0, "tab 0 is still the active tab");
    assert_eq!(m.group(0).unwrap().active_tab, 1);
}

#[test]
fn move_tab_keeps_custom_titles_and_renumbers_ordinals() {
    let mut m = rearrange();
    ok(
        &mut m,
        SessionOp::RenameTab {
            tab: 1,
            title: "build".into(),
        },
    );
    ok(&mut m, mv(1, Some(0)));
    assert_eq!(tab_titles(&m), vec!["build", "2", "3"]);
    ok(&mut m, mv(2, Some(0)));
    assert_eq!(tab_ids(&m), vec![1, 2, 0]);
    assert_eq!(tab_titles(&m), vec!["build", "2", "3"]);
}

#[test]
fn move_tab_on_a_single_tab_group() {
    let mut m = two_groups();
    // One tab: the only place is where it is, so nothing moves and nothing is
    // refused (the client never sends it, but a stale one is harmless).
    let only = m.active().unwrap().tabs[0].id;
    noop(&mut m, mv(only, None));
    assert_eq!(
        err(&mut m, mv(only, Some(only))),
        OpError::NoEffect(NoEffect::NotRearrangeable)
    );
}

#[test]
fn move_tab_does_not_touch_other_groups() {
    let mut m = rearrange();
    let before = m.group(0).unwrap().clone();
    let (g2, _, _) = add_group(&mut m, "app/feat", GroupKind::Branch);
    let other = m.group(g2).unwrap().clone();
    ok(&mut m, mv(0, None));
    assert_eq!(m.group(g2).unwrap(), &other);
    assert_ne!(m.group(0).unwrap().tabs, before.tabs);
    // The shared active group did not move either.
    assert_eq!(m.active().unwrap().id, g2);
}

// ------------------------------------------------------------ BreakPaneToTab

#[test]
fn break_pane_to_tab_keeps_the_pane_id_and_its_process() {
    // `session.rs` `break_pane_to_tab_keeps_the_pane_id`.
    let mut m = rearrange();
    let new_tab = m.next_tab_id();
    let fx = ok(
        &mut m,
        SessionOp::BreakPaneToTab {
            pane: 1,
            tab: new_tab,
        },
    );
    assert_eq!(
        tab_panes(&m),
        vec![vec![0], vec![1], vec![2], vec![3]],
        "the pane sits in a tab of its own right after the source"
    );
    assert_eq!(tab_ids(&m), vec![0, new_tab, 1, 2]);
    // The new tab is active and focused on the pane; the process is untouched.
    assert_eq!(m.group(0).unwrap().active_tab, 1);
    assert_eq!(m.group(0).unwrap().tabs[1].focused, 1);
    assert_eq!(tab_of(&m, 1).panes[&1].session.as_deref(), Some("s1"));
    assert!(fx.released().is_empty(), "nothing is killed or detached");
    // The moved pane was already eligible (it was in the active tab), so it is
    // not asked to spawn again: a live pane must never be respawned.
    assert_eq!(fx.spawned(), Vec::<PaneId>::new());
    assert_eq!(persist_of(&fx), vec![NOW]);
    // Pane 1 held focus in the source: the source's focus falls back to its
    // first pane.
    assert_eq!(m.tab(0).unwrap().1.focused, 0);
    assert!(fx.view.contains(&ViewEffect::LayoutChanged { tab: 0 }));
    assert!(
        fx.view
            .contains(&ViewEffect::LayoutChanged { tab: new_tab })
    );
    assert!(fx.view.contains(&ViewEffect::TabsChanged { group: 0 }));
    assert!(
        fx.view
            .contains(&ViewEffect::TabFocusChanged { tab: 0, pane: 0 })
    );
    // Chips read by position.
    assert_eq!(tab_titles(&m), vec!["1", "2", "3", "4"]);
    // The shared focus is the new tab's pane.
    assert_eq!(
        focus_of(&m),
        Focus {
            group: 0,
            tab: new_tab,
            pane: 1
        }
    );
}

#[test]
fn breaking_the_only_pane_of_a_tab_is_refused() {
    // The host answers `false` ("Pane is the tab's only pane"); the model
    // refuses the way `ClosePane`/`PromotePaneToPin` do.
    let mut m = rearrange();
    let new_tab = m.next_tab_id();
    assert_eq!(
        err(
            &mut m,
            SessionOp::BreakPaneToTab {
                pane: 2,
                tab: new_tab
            }
        ),
        OpError::LastPane { tab: 1 }
    );
    // And breaking the same pane twice: after the first break it is alone.
    ok(
        &mut m,
        SessionOp::BreakPaneToTab {
            pane: 1,
            tab: new_tab,
        },
    );
    let again = m.next_tab_id();
    assert_eq!(
        err(
            &mut m,
            SessionOp::BreakPaneToTab {
                pane: 1,
                tab: again
            }
        ),
        OpError::LastPane { tab: new_tab }
    );
}

#[test]
fn break_pane_to_tab_from_a_background_tab_keeps_its_position() {
    // The pane's own tab decides where the new one goes, not the active tab.
    let mut m = rearrange();
    ok(&mut m, mv(0, None));
    assert_eq!(tab_ids(&m), vec![1, 2, 0]);
    let new_tab = m.next_tab_id();
    ok(
        &mut m,
        SessionOp::BreakPaneToTab {
            pane: 0,
            tab: new_tab,
        },
    );
    assert_eq!(tab_panes(&m), vec![vec![2], vec![3], vec![1], vec![0]]);
    assert_eq!(tab_ids(&m)[3], new_tab);
    assert_eq!(m.group(0).unwrap().active_tab, 3);
}

#[test]
fn break_pane_to_tab_validates_ids_and_pins() {
    let mut m = rearrange();
    let next = m.next_tab_id();
    // The new tab id must be exactly the next one.
    assert!(matches!(
        err(
            &mut m,
            SessionOp::BreakPaneToTab {
                pane: 1,
                tab: next + 1
            }
        ),
        OpError::IdNotFresh {
            kind: IdKind::Tab,
            ..
        }
    ));
    // A used id is not new.
    assert!(matches!(
        err(&mut m, SessionOp::BreakPaneToTab { pane: 1, tab: 0 }),
        OpError::IdNotFresh {
            kind: IdKind::Tab,
            ..
        }
    ));
    assert_eq!(
        err(
            &mut m,
            SessionOp::BreakPaneToTab {
                pane: 99,
                tab: next
            }
        ),
        OpError::UnknownPane(99)
    );
    // A pinned pane is not a leaf of any tab: nothing to break out.
    ok(&mut m, SessionOp::PromotePaneToPin { pane: 1 });
    assert_eq!(
        err(&mut m, SessionOp::BreakPaneToTab { pane: 1, tab: next }),
        OpError::UnknownPane(1)
    );
}

#[test]
fn break_pane_to_tab_takes_a_stack_member_out_of_its_stack() {
    let mut m = SessionModel::new();
    let (g, t) = add_tree_group(&mut m, "g", stack(&[0, 1, 2], 1), 1);
    let new_tab = m.next_tab_id();
    ok(
        &mut m,
        SessionOp::BreakPaneToTab {
            pane: 1,
            tab: new_tab,
        },
    );
    // The expanded member went with it: the next one takes the slot.
    assert_eq!(m.tab(t).unwrap().1.tree, stack(&[0, 2], 1));
    assert_eq!(m.group(g).unwrap().tabs.len(), 2);
    assert_eq!(m.tab(new_tab).unwrap().1.tree, leaf(1));
}

#[test]
fn break_pane_to_tab_respects_the_tab_limit() {
    let mut m = rearrange();
    while m.group(0).unwrap().tabs.len() < MAX_TABS_PER_GROUP {
        add_tab(&mut m, 0);
    }
    assert_eq!(m.group(0).unwrap().tabs.len(), MAX_TABS_PER_GROUP);
    let new_tab = m.next_tab_id();
    assert_eq!(
        err(
            &mut m,
            SessionOp::BreakPaneToTab {
                pane: 1,
                tab: new_tab
            }
        ),
        OpError::TabLimit { group: 0 }
    );
}

// ---------------------------------------------------------- MovePaneToTab

#[test]
fn move_pane_to_the_next_tab_keeps_the_pane_id() {
    // `session.rs` `move_pane_to_adjacent_tab_keeps_the_pane_id`.
    let mut m = rearrange();
    let fx = ok(&mut m, SessionOp::MovePaneToTab { pane: 1, tab: 1 });
    assert_eq!(tab_panes(&m), vec![vec![0], vec![2, 1], vec![3]]);
    assert_eq!(m.group(0).unwrap().active_tab, 1);
    assert_eq!(m.tab(1).unwrap().1.focused, 1);
    assert_eq!(tab_of(&m, 1).panes[&1].session.as_deref(), Some("s1"));
    assert!(fx.released().is_empty());
    // Only what newly enters the pre-warm radius is spawned (pane 3, in the
    // tab after the one now shown), never the moved pane 1, which is live.
    // The authority must additionally skip any pane it already holds a
    // runtime for (see `AuthorityEffect::Spawn`): a live pane is never
    // respawned.
    assert_eq!(fx.spawned(), vec![3]);
    assert_eq!(persist_of(&fx), vec![NOW]);
    assert!(fx.view.contains(&ViewEffect::LayoutChanged { tab: 0 }));
    assert!(fx.view.contains(&ViewEffect::LayoutChanged { tab: 1 }));
    assert!(
        fx.view
            .contains(&ViewEffect::TabFocusChanged { tab: 1, pane: 1 })
    );
    assert_eq!(
        focus_of(&m),
        Focus {
            group: 0,
            tab: 1,
            pane: 1
        }
    );
    // Moving back left leaves tab 1 with its original pane.
    ok(&mut m, SessionOp::MovePaneToTab { pane: 1, tab: 0 });
    assert_eq!(tab_panes(&m), vec![vec![0, 1], vec![2], vec![3]]);
    assert_eq!(m.group(0).unwrap().active_tab, 0);
    // A tab's last pane stays put.
    assert_eq!(
        err(&mut m, SessionOp::MovePaneToTab { pane: 3, tab: 1 }),
        OpError::LastPane { tab: 2 }
    );
}

#[test]
fn move_pane_to_tab_refuses_the_own_tab_a_missing_tab_and_another_group() {
    let mut m = rearrange();
    assert_eq!(
        err(&mut m, SessionOp::MovePaneToTab { pane: 1, tab: 0 }),
        OpError::NoEffect(NoEffect::NotRearrangeable)
    );
    assert_eq!(
        err(&mut m, SessionOp::MovePaneToTab { pane: 1, tab: 99 }),
        OpError::UnknownTab(99)
    );
    assert_eq!(
        err(&mut m, SessionOp::MovePaneToTab { pane: 99, tab: 1 }),
        OpError::UnknownPane(99)
    );
    // Another group's tab: a process would change worktrees. Refused.
    let (_, other_tab, _) = add_group(&mut m, "app/feat", GroupKind::Branch);
    assert_eq!(
        err(
            &mut m,
            SessionOp::MovePaneToTab {
                pane: 1,
                tab: other_tab
            }
        ),
        OpError::NoEffect(NoEffect::NotRearrangeable)
    );
    // A pin is not in any tab.
    ok(&mut m, SessionOp::PromotePaneToPin { pane: 1 });
    assert_eq!(
        err(&mut m, SessionOp::MovePaneToTab { pane: 1, tab: 1 }),
        OpError::UnknownPane(1)
    );
}

#[test]
fn move_pane_to_tab_respects_the_pane_limit() {
    // The host does not check this on its path; the model must (invariant 4).
    let mut m = rearrange();
    for _ in 1..MAX_PANES_PER_TAB {
        split(&mut m, 2, Dir::Row);
    }
    assert_eq!(m.tab(1).unwrap().1.panes.len(), MAX_PANES_PER_TAB);
    assert_eq!(
        err(&mut m, SessionOp::MovePaneToTab { pane: 1, tab: 1 }),
        OpError::PaneLimit { tab: 1 }
    );
}

#[test]
fn move_pane_into_a_stack_wraps_the_tree_instead_of_losing_the_pane() {
    let mut m = rearrange();
    let extra = m.next_pane_id();
    ok(&mut m, layout(1, stack(&[2, extra], 0), 2));
    ok(&mut m, SessionOp::MovePaneToTab { pane: 1, tab: 1 });
    let tab = m.tab(1).unwrap().1;
    assert_eq!(tab.focused, 1);
    let mut leaves = tab.tree.pane_ids();
    leaves.sort_unstable();
    assert_eq!(leaves, vec![1, 2, extra]);
    assert_eq!(m.validate(), Ok(()));
}

#[test]
fn move_pane_out_of_a_stack_keeps_the_same_member_expanded() {
    let mut m = SessionModel::new();
    let (g, t) = add_tree_group(&mut m, "g", stack(&[0, 1, 2], 2), 2);
    let (t2, _) = add_tab(&mut m, g);
    ok(&mut m, SessionOp::MovePaneToTab { pane: 0, tab: t2 });
    assert_eq!(m.tab(t).unwrap().1.tree, stack(&[1, 2], 1));
}

#[test]
fn rearranging_leaves_the_pin_strip_and_other_groups_alone() {
    // Zoom is a per-client view (`ClientView::grow`), never in the model: the
    // host's `grow = Tiled` resets are each client's own business. The ops
    // touch trees, slots and the active pointers, nothing else.
    let mut m = rearrange();
    let pinned = split(&mut m, 2, Dir::Row);
    ok(&mut m, SessionOp::PromotePaneToPin { pane: pinned });
    let (g2, _, _) = add_group(&mut m, "app/feat", GroupKind::Branch);
    let (pins, visible, ratio) = (m.pins.clone(), m.pin_strip_visible, m.pin_strip_ratio);
    let other = m.group(g2).unwrap().clone();
    let second = split(&mut m, 2, Dir::Row);
    let new_tab = m.next_tab_id();
    ok(
        &mut m,
        SessionOp::BreakPaneToTab {
            pane: second,
            tab: new_tab,
        },
    );
    ok(&mut m, SessionOp::MovePaneToTab { pane: 0, tab: 1 });
    ok(&mut m, mv(0, None));
    assert_eq!(
        (m.pins.clone(), m.pin_strip_visible, m.pin_strip_ratio),
        (pins, visible, ratio)
    );
    assert_eq!(m.group(g2).unwrap(), &other);
}

// -------------------------------------------------------- wire and replica

#[test]
fn a_client_breaks_a_pane_out_with_a_placeholder_tab_id() {
    let mut auth = rearrange();
    let mut ids = ClientIds::new();
    let mut replica = Replica::new(7, auth.clone());
    let local = replica.mint_tab().unwrap();
    assert!(is_local_id(local));

    let sent = replica
        .submit(SessionOp::BreakPaneToTab {
            pane: 1,
            tab: local,
        })
        .unwrap();
    // The prediction already shows the pane in its own tab.
    assert_eq!(replica.model().group(0).unwrap().tabs.len(), 4);

    let applied = auth.apply_request(&mut ids, &sent.request).unwrap();
    assert_eq!(auth.validate(), Ok(()));
    let real = auth.group(0).unwrap().tabs[1].id;
    assert_eq!(real, 3, "the authority minted the next real tab id");
    let Reply::Delta(delta) = applied.reply else {
        panic!("a changing op answers with a delta");
    };
    assert_eq!(
        delta.ids,
        vec![IdBinding {
            kind: IdKind::Tab,
            local,
            id: real
        }]
    );
    replica.on_delta(&delta).unwrap();
    assert_eq!(replica.confirmed(), &auth);
    assert_eq!(
        replica
            .model()
            .group(0)
            .unwrap()
            .tabs
            .iter()
            .map(|t| t.id)
            .collect::<Vec<_>>(),
        auth.group(0)
            .unwrap()
            .tabs
            .iter()
            .map(|t| t.id)
            .collect::<Vec<_>>()
    );

    // The same placeholder cannot introduce a second tab.
    let again = SessionOp::BreakPaneToTab {
        pane: 0,
        tab: local,
    };
    assert_eq!(
        ids.resolve(&auth, &again).unwrap_err(),
        OpError::LocalIdReused(local)
    );
    // A real tab id where a new one belongs is refused.
    assert_eq!(
        ids.resolve(
            &auth,
            &SessionOp::BreakPaneToTab {
                pane: 0,
                tab: auth.next_tab_id()
            }
        )
        .unwrap_err(),
        OpError::NotLocalId {
            kind: IdKind::Tab,
            id: auth.next_tab_id()
        }
    );
}

#[test]
fn move_ops_replicate_to_a_follower_and_round_trip_through_serde() {
    let mut auth = rearrange();
    let mut follower = auth.clone();
    let new_tab = auth.next_tab_id();
    for op in [
        SessionOp::MoveTab {
            tab: 0,
            before: None,
        },
        SessionOp::MovePaneToTab { pane: 1, tab: 1 },
        SessionOp::BreakPaneToTab {
            pane: 1,
            tab: new_tab,
        },
    ] {
        let json = serde_json::to_string(&op).unwrap();
        assert_eq!(serde_json::from_str::<SessionOp>(&json).unwrap(), op);
        let (fx, delta) = auth.apply_with_delta(&op).unwrap();
        let view = follower.apply_delta(&delta.unwrap()).unwrap();
        assert_eq!(view, fx.view, "{}", op.name());
        assert_eq!(follower, auth, "{}", op.name());
    }
    assert_eq!(
        serde_json::to_value(SessionOp::MoveTab {
            tab: 4,
            before: Some(1)
        })
        .unwrap(),
        serde_json::json!({"op": "move_tab", "tab": 4, "before": 1})
    );
    assert_eq!(
        serde_json::to_value(SessionOp::BreakPaneToTab { pane: 4, tab: 5 }).unwrap(),
        serde_json::json!({"op": "break_pane_to_tab", "pane": 4, "tab": 5})
    );
    assert_eq!(
        serde_json::to_value(SessionOp::MovePaneToTab { pane: 4, tab: 5 }).unwrap(),
        serde_json::json!({"op": "move_pane_to_tab", "pane": 4, "tab": 5})
    );
    // A missing `before` is the end, so an op without it still parses.
    assert_eq!(
        serde_json::from_str::<SessionOp>(r#"{"op":"move_tab","tab":4}"#).unwrap(),
        SessionOp::MoveTab {
            tab: 4,
            before: None
        }
    );
    assert_eq!(
        serde_json::to_value(SessionOp::MoveTab {
            tab: 4,
            before: None
        })
        .unwrap(),
        serde_json::json!({"op": "move_tab", "tab": 4, "before": null})
    );
    // The persisted form survives a restore.
    let json = serde_json::to_string(&auth).unwrap();
    assert_eq!(serde_json::from_str::<SessionModel>(&json).unwrap(), auth);
}

#[test]
fn swapping_still_works_after_a_move() {
    // A moved pane lands in a tree the other ops can edit.
    let mut m = rearrange();
    ok(&mut m, SessionOp::MovePaneToTab { pane: 1, tab: 1 });
    ok(&mut m, SessionOp::SwapPanes { a: 1, b: 2 });
    assert_eq!(m.tab(1).unwrap().1.tree.pane_ids(), vec![1, 2]);
}

/// The layout writes in `fx`.
fn persist_of(fx: &Effects) -> Vec<AuthorityEffect> {
    fx.authority
        .iter()
        .filter(|e| matches!(e, AuthorityEffect::PersistLayout { .. }))
        .cloned()
        .collect()
}
