//! Every op: success shape, rejections, and the rules that are not about the
//! host (those are in `fidelity`).

use crate::center::{Dir, Move, Side};

use super::*;

const PERSIST_NOW: AuthorityEffect = AuthorityEffect::PersistLayout {
    when: PersistWhen::Now,
};
const PERSIST_LATER: AuthorityEffect = AuthorityEffect::PersistLayout {
    when: PersistWhen::Debounced,
};

#[test]
fn add_group_activates_and_bumps_counters() {
    let mut m = SessionModel::new();
    let fx = ok(
        &mut m,
        SessionOp::AddGroup {
            group: Group::new(
                0,
                "app/home",
                GroupKind::Home,
                "/h",
                Tab::single(0, "1", 0, live("s0")),
            ),
            activate: true,
        },
    );
    assert_eq!((m.active_group, m.rev), (0, 1));
    assert_eq!((m.next_group, m.next_tab, m.next_pane), (1, 1, 1));
    assert_eq!(
        fx.spawned(),
        vec![0],
        "the shown pane is materialized (attached)"
    );
    assert!(fx.view.contains(&ViewEffect::GroupsChanged));
    assert!(fx.view.contains(&ViewEffect::LayoutChanged { tab: 0 }));
    assert!(fx.view.contains(&ViewEffect::FocusChanged {
        focus: Some(Focus {
            group: 0,
            tab: 0,
            pane: 0
        })
    }));
    assert!(fx.authority.contains(&PERSIST_LATER));
    assert_eq!(m.workspace_active.get(""), Some(&0));
}

#[test]
fn add_group_rejections() {
    let mut m = two_groups();
    let g = |id, name: &str, tab, pane| {
        Group::new(
            id,
            name,
            GroupKind::Branch,
            "/p",
            Tab::single(tab, "1", pane, slot()),
        )
    };
    let add = |group| SessionOp::AddGroup {
        group,
        activate: true,
    };
    assert_eq!(
        err(&mut m, add(g(2, "app/feat", 2, 2))),
        OpError::DuplicateGroupName("app/feat".into())
    );
    // Ids must be exactly the next ones, whichever kind is off.
    for (group, kind, id) in [
        (g(5, "x", 2, 2), IdKind::Group, 5),
        (g(2, "x", 9, 2), IdKind::Tab, 9),
        (g(2, "x", 2, 9), IdKind::Pane, 9),
        (g(1, "x", 2, 2), IdKind::Group, 1),
    ] {
        assert!(
            matches!(err(&mut m, add(group)), OpError::IdNotFresh { kind: k, id: i, .. } if (k, i) == (kind, id)),
            "{kind:?} {id}"
        );
    }
    assert_eq!(
        err(&mut m, add(g(u32::MAX, "x", 2, 2))),
        OpError::ReservedId {
            kind: IdKind::Group,
            id: u32::MAX
        }
    );
    assert_eq!(
        err(&mut m, add(g(LOCAL_ID_BASE, "x", 2, 2))),
        OpError::UnresolvedId {
            kind: IdKind::Group,
            id: LOCAL_ID_BASE
        }
    );
    // A malformed group: empty name, then a repeated leaf.
    assert_eq!(
        err(&mut m, add(g(2, "", 2, 2))),
        OpError::Malformed(Violation::EmptyGroupName(2))
    );
    let mut bad = g(2, "x", 2, 2);
    bad.tabs[0].tree = row(vec![leaf(2), leaf(2)]);
    assert_eq!(
        err(&mut m, add(bad)),
        OpError::Malformed(Violation::MalformedTree {
            tab: 2,
            fault: TreeFault::DuplicateLeaf(2)
        })
    );
    // More panes than a tab may hold.
    let mut wide = g(2, "x", 2, 2);
    let ids: Vec<u32> = (2..2 + MAX_PANES_PER_TAB as u32 + 1).collect();
    wide.tabs[0].tree = stack(&ids, 0);
    wide.tabs[0].panes = ids.iter().map(|p| (*p, slot())).collect();
    assert_eq!(err(&mut m, add(wide)), OpError::PaneLimit { tab: 2 });
    // A session already attached elsewhere.
    let mut dup = g(2, "x", 2, 2);
    dup.tabs[0].panes.insert(2, live("s0"));
    assert_eq!(err(&mut m, add(dup)), OpError::SessionInUse("s0".into()));

    // An incoming drawer cannot claim a session already owned by a center
    // pane or by another group's drawer. Rejection is atomic, including rev.
    let mut drawer_on_center = g(2, "x", 2, 2);
    drawer_on_center.drawer.session = Some("s0".into());
    let before = m.clone();
    assert_eq!(
        err(&mut m, add(drawer_on_center)),
        OpError::SessionInUse("s0".into())
    );
    assert_eq!(m, before);

    let mut with_drawer = SessionModel::new();
    let mut owner = g(0, "owner", 0, 0);
    owner.drawer.session = Some("drawer-s".into());
    ok(&mut with_drawer, add(owner));
    let mut collision = g(1, "collision", 1, 1);
    collision.drawer.session = Some("drawer-s".into());
    let before = with_drawer.clone();
    assert_eq!(
        err(&mut with_drawer, add(collision)),
        OpError::SessionInUse("drawer-s".into())
    );
    assert_eq!(with_drawer, before);
}

#[test]
fn add_group_respects_the_group_limit() {
    let mut m = SessionModel::new();
    for i in 0..MAX_GROUPS as u32 {
        ok(
            &mut m,
            SessionOp::AddGroup {
                group: Group::new(
                    i,
                    format!("g{i}"),
                    GroupKind::Branch,
                    "",
                    Tab::single(i, "1", i, slot()),
                ),
                activate: false,
            },
        );
    }
    let i = MAX_GROUPS as u32;
    assert_eq!(
        err(
            &mut m,
            SessionOp::AddGroup {
                group: Group::new(
                    i,
                    "over",
                    GroupKind::Branch,
                    "",
                    Tab::single(i, "1", i, slot())
                ),
                activate: true,
            }
        ),
        OpError::GroupLimit
    );
}

#[test]
fn add_tab_activates_the_new_tab_with_an_ordinal_title() {
    let mut m = two_groups();
    let (tab, pane) = (m.next_tab_id(), m.next_pane_id());
    let fx = ok(
        &mut m,
        SessionOp::AddTab {
            group: 1,
            tab,
            pane,
            title: None,
            slot: slot(),
        },
    );
    let g = m.group(1).unwrap();
    assert_eq!(g.active_tab, 1);
    assert_eq!(g.tabs[1].title, "2");
    assert!(fx.view.contains(&ViewEffect::TabsChanged { group: 1 }));
    assert!(fx.authority.contains(&PERSIST_LATER));
    // The new tab is the shown one: its pane is materialized.
    assert_eq!(fx.spawned(), vec![pane]);
    // A tool tab: a slot carrying a tool, an explicit title.
    let (tab, pane) = (m.next_tab_id(), m.next_pane_id());
    ok(
        &mut m,
        SessionOp::AddTab {
            group: 1,
            tab,
            pane,
            title: Some("lazygit".into()),
            slot: PaneSlot {
                tool: Some("lazygit".into()),
                ..slot()
            },
        },
    );
    assert_eq!(m.group(1).unwrap().tabs[2].title, "lazygit");
    assert_eq!(
        tab_of(&m, pane).panes[&pane].tool.as_deref(),
        Some("lazygit")
    );
}

#[test]
fn add_tab_rejections() {
    let mut m = two_groups();
    let add = |group, tab, pane, title: Option<&str>, slot| SessionOp::AddTab {
        group,
        tab,
        pane,
        title: title.map(str::to_owned),
        slot,
    };
    assert_eq!(
        err(&mut m, add(9, 2, 2, None, slot())),
        OpError::UnknownGroup(9)
    );
    assert!(matches!(
        err(&mut m, add(1, 0, 2, None, slot())),
        OpError::IdNotFresh {
            kind: IdKind::Tab,
            ..
        }
    ));
    assert!(matches!(
        err(&mut m, add(1, 2, 0, None, slot())),
        OpError::IdNotFresh {
            kind: IdKind::Pane,
            ..
        }
    ));
    assert_eq!(
        err(&mut m, add(1, 2, 2, Some(""), slot())),
        OpError::EmptyTitle
    );
    assert_eq!(
        err(
            &mut m,
            add(1, 2, 2, Some(&"x".repeat(MAX_TEXT_LEN + 1)), slot())
        ),
        OpError::TextTooLong
    );
    assert_eq!(
        err(&mut m, add(1, 2, 2, None, live("s0"))),
        OpError::SessionInUse("s0".into())
    );
}

#[test]
fn add_tab_respects_the_tab_limit() {
    let mut m = two_groups();
    while m.group(1).unwrap().tabs.len() < MAX_TABS_PER_GROUP {
        add_tab(&mut m, 1);
    }
    let (tab, pane) = (m.next_tab_id(), m.next_pane_id());
    assert_eq!(
        err(
            &mut m,
            SessionOp::AddTab {
                group: 1,
                tab,
                pane,
                title: None,
                slot: slot()
            }
        ),
        OpError::TabLimit { group: 1 }
    );
}

#[test]
fn ids_are_never_reused_after_close() {
    let mut m = two_groups();
    let (t, p) = add_tab(&mut m, 1);
    ok(&mut m, close_tab(t));
    // The next ids are past the closed ones, and the closed ones are refused.
    assert_eq!((m.next_tab_id(), m.next_pane_id()), (t + 1, p + 1));
    assert!(matches!(
        err(
            &mut m,
            SessionOp::AddTab {
                group: 1,
                tab: t,
                pane: p + 1,
                title: None,
                slot: slot()
            }
        ),
        OpError::IdNotFresh {
            kind: IdKind::Tab,
            ..
        }
    ));
    assert_eq!(
        err(&mut m, SessionOp::ClosePane { pane: p }),
        OpError::UnknownPane(p)
    );
}

#[test]
fn close_tab_rejections_and_releases() {
    let mut m = two_groups();
    assert_eq!(err(&mut m, close_tab(1)), OpError::LastTab { group: 1 });
    assert_eq!(err(&mut m, close_tab(9)), OpError::UnknownTab(9));
    let (t, p) = add_tab(&mut m, 1);
    let fx = ok(&mut m, close_tab(t));
    assert_eq!(fx.released(), vec![p]);
    assert!(matches!(
        fx.authority
            .iter()
            .find(|e| matches!(e, AuthorityEffect::Release { .. })),
        Some(AuthorityEffect::Release {
            mode: ReleaseMode::Kill,
            session: Some(_),
            ..
        })
    ));
    assert!(fx.authority.contains(&PERSIST_NOW));
    assert!(fx.view.contains(&ViewEffect::TabsChanged { group: 1 }));
}

#[test]
fn close_group_adjusts_active_and_releases_every_pane() {
    let mut m = two_groups();
    add_group(&mut m, "app/third", GroupKind::Branch);
    add_tab(&mut m, 2);
    assert_eq!(m.active_group, 2);
    // Closing an earlier group keeps the same group active.
    let fx = ok(
        &mut m,
        SessionOp::CloseGroup {
            group: 0,
            mode: ReleaseMode::Kill,
        },
    );
    assert_eq!(m.active().map(|g| g.id), Some(2));
    assert_eq!(fx.released(), vec![0]);
    // Closing the active last group clamps to the new last.
    let fx = ok(
        &mut m,
        SessionOp::CloseGroup {
            group: 2,
            mode: ReleaseMode::Kill,
        },
    );
    assert_eq!((m.active_group, m.active().map(|g| g.id)), (0, Some(1)));
    assert_eq!(fx.released().len(), 2, "both tabs' panes");
    assert_eq!(
        err(
            &mut m,
            SessionOp::CloseGroup {
                group: 9,
                mode: ReleaseMode::Kill
            }
        ),
        OpError::UnknownGroup(9)
    );
    // Removing the last group leaves an empty, valid session.
    ok(
        &mut m,
        SessionOp::CloseGroup {
            group: 1,
            mode: ReleaseMode::Kill,
        },
    );
    assert!(m.groups.is_empty() && m.focus().is_none());
    assert!(m.workspace_active.is_empty());
}

#[test]
fn split_focuses_the_new_pane_and_it_is_shown() {
    let mut m = two_groups();
    let new = m.next_pane_id();
    let fx = ok(
        &mut m,
        SessionOp::SplitPane {
            pane: 1,
            dir: Dir::Row,
            new,
            slot: slot(),
        },
    );
    let t = tab_of(&m, 1);
    assert_eq!(t.focused, new);
    assert_eq!(t.tree.pane_ids(), vec![1, new]);
    assert_eq!(
        fx.spawned(),
        vec![new],
        "only the new pane: pane 1 was already materialized"
    );
    assert!(fx.view.contains(&ViewEffect::LayoutChanged { tab: 1 }));
    assert!(
        fx.view
            .contains(&ViewEffect::TabFocusChanged { tab: 1, pane: new })
    );
    assert!(fx.view.contains(&ViewEffect::FocusChanged {
        focus: Some(Focus {
            group: 1,
            tab: 1,
            pane: new
        })
    }));
}

#[test]
fn split_rejections() {
    let mut m = two_groups();
    let splitop = |pane, new, slot| SessionOp::SplitPane {
        pane,
        dir: Dir::Row,
        new,
        slot,
    };
    assert_eq!(err(&mut m, splitop(9, 2, slot())), OpError::UnknownPane(9));
    assert!(matches!(
        err(&mut m, splitop(1, 0, slot())),
        OpError::IdNotFresh { .. }
    ));
    assert_eq!(
        err(&mut m, splitop(1, 2, live("s0"))),
        OpError::SessionInUse("s0".into())
    );
    // Only a tiled leaf can be split, not a stack member.
    add_tree_group(&mut m, "stacked", stack(&[2, 3], 0), 2);
    assert_eq!(
        err(&mut m, splitop(2, 4, slot())),
        OpError::NotSplittable(2)
    );
    // The pane limit.
    let mut m = two_groups();
    let mut last = 1;
    for _ in 1..MAX_PANES_PER_TAB {
        last = split(&mut m, last, Dir::Col);
    }
    let new = m.next_pane_id();
    assert_eq!(
        err(
            &mut m,
            SessionOp::SplitPane {
                pane: last,
                dir: Dir::Row,
                new,
                slot: slot()
            }
        ),
        OpError::PaneLimit { tab: 1 }
    );
}

#[test]
fn close_pane_focus_rules() {
    let mut m = two_groups();
    let b = split(&mut m, 1, Dir::Row);
    let c = split(&mut m, b, Dir::Row);
    assert_eq!(focus_of(&m).pane, c);
    // Closing an unfocused pane keeps focus.
    let fx = ok(&mut m, SessionOp::ClosePane { pane: b });
    assert_eq!(focus_of(&m).pane, c);
    assert_eq!(fx.released(), vec![b]);
    assert!(fx.authority.contains(&PERSIST_NOW));
    // Closing the focused pane focuses the first in tree order (close.rs:43-48).
    ok(&mut m, SessionOp::ClosePane { pane: c });
    assert_eq!(focus_of(&m).pane, 1);
    // The last pane of a tab is refused.
    assert_eq!(
        err(&mut m, SessionOp::ClosePane { pane: 1 }),
        OpError::LastPane { tab: 1 }
    );
    assert_eq!(
        err(&mut m, SessionOp::ClosePane { pane: 99 }),
        OpError::UnknownPane(99)
    );
}

#[test]
fn close_pane_removes_the_sole_member_of_a_nested_stack() {
    // The reachable-from-the-TUI bug: `Row[a, Stack[b, c]]`, close c, close b.
    // The tree used to refuse the second close after emptying the stack in
    // place. Both close now; the tree is `Leaf a` and nothing is orphaned.
    let mut m = SessionModel::new();
    let (_, tab) = add_tree_group(&mut m, "g", row(vec![leaf(0), stack(&[1, 2], 0)]), 0);
    let fx = ok(&mut m, SessionOp::ClosePane { pane: 2 });
    assert_eq!(fx.released(), vec![2]);
    assert_eq!(
        m.tab(tab).unwrap().1.tree,
        row(vec![leaf(0), stack(&[1], 0)])
    );
    let fx = ok(&mut m, SessionOp::ClosePane { pane: 1 });
    assert_eq!(fx.released(), vec![1], "the PTY is released, not orphaned");
    let t = m.tab(tab).unwrap().1;
    assert_eq!(t.tree, leaf(0));
    assert_eq!(t.panes.keys().copied().collect::<Vec<_>>(), vec![0]);
}

#[test]
fn detach_pane_leaves_the_process_alive() {
    let mut m = two_groups();
    let b = split(&mut m, 1, Dir::Row);
    ok(
        &mut m,
        SessionOp::SetPaneSession {
            pane: b,
            session: "pin".into(),
        },
    );
    let fx = ok(&mut m, SessionOp::DetachPane { pane: b });
    assert_eq!(
        fx.authority
            .iter()
            .find(|e| matches!(e, AuthorityEffect::Release { .. })),
        Some(&AuthorityEffect::Release {
            pane: b,
            session: Some("pin".into()),
            mode: ReleaseMode::Detach
        })
    );
    assert_eq!(tab_of(&m, 1).tree, leaf(1));
    // Same refusals as close: the sole pane cannot be promoted away.
    assert_eq!(
        err(&mut m, SessionOp::DetachPane { pane: 1 }),
        OpError::LastPane { tab: 1 }
    );
}

#[test]
fn promote_moves_pane_and_session_into_pin_atomically() {
    let mut m = two_groups();
    let pane = split(&mut m, 1, Dir::Row);
    ok(
        &mut m,
        SessionOp::SetPaneSession {
            pane,
            session: "pin-session".into(),
        },
    );

    let fx = ok(&mut m, SessionOp::PromotePaneToPin { pane });
    assert_eq!(
        m.tab(1)
            .unwrap()
            .1
            .panes
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        vec![1]
    );
    assert_eq!(
        m.pins,
        vec![PinnedPane {
            pane,
            slot: live("pin-session")
        }]
    );
    assert_eq!(fx.released(), vec![pane]);
    assert!(fx.authority.contains(&AuthorityEffect::Release {
        pane,
        session: Some("pin-session".into()),
        mode: ReleaseMode::Detach,
    }));
    assert!(fx.view.contains(&ViewEffect::PinStripChanged));

    assert_eq!(
        err(&mut m, SessionOp::PromotePaneToPin { pane: 1 }),
        OpError::LastPane { tab: 1 }
    );
    let unpin = ok(&mut m, SessionOp::UnpinPane { pane });
    assert_eq!(m.pins, Vec::<PinnedPane>::new());
    assert_eq!(unpin.released(), vec![pane]);
    assert_eq!(
        unpin
            .authority
            .iter()
            .filter(|effect| matches!(effect, AuthorityEffect::Release { .. }))
            .count(),
        1
    );
    assert!(unpin.authority.contains(&AuthorityEffect::Release {
        pane,
        session: Some("pin-session".into()),
        mode: ReleaseMode::Kill,
    }));
}

#[test]
fn promote_pin_to_center_preserves_process_and_existing_center_panes() {
    let mut m = two_groups();
    let pane = split(&mut m, 1, Dir::Row);
    ok(
        &mut m,
        SessionOp::SetPaneSession {
            pane,
            session: "return-session".into(),
        },
    );
    ok(&mut m, SessionOp::PromotePaneToPin { pane });
    let prior_center: Vec<_> = m.active_tab().unwrap().tree.pane_ids();

    let target_tab = m.active_tab().unwrap().id;
    let fx = ok(
        &mut m,
        SessionOp::PromotePinToCenter {
            pane,
            tab: target_tab,
        },
    );
    assert!(m.pins.is_empty());
    let tab = m.active_tab().unwrap();
    assert!(tab.has_pane(pane));
    assert_eq!(tab.panes[&pane].session.as_deref(), Some("return-session"));
    for existing in prior_center {
        assert!(tab.has_pane(existing), "center pane {existing} survives");
    }
    assert!(
        fx.released().is_empty(),
        "promotion keeps the process alive"
    );
    assert!(fx.view.contains(&ViewEffect::PinStripChanged));
}

#[test]
fn promotion_preserves_a_pending_attach_until_it_completes() {
    let mut m = two_groups();
    let pane = m.next_pane_id();
    ok(
        &mut m,
        SessionOp::SplitPane {
            pane: 1,
            dir: Dir::Row,
            new: pane,
            slot: PaneSlot {
                startup_input: Some("pending command".into()),
                ..PaneSlot::default()
            },
        },
    );
    ok(&mut m, SessionOp::PromotePaneToPin { pane });
    assert_eq!(
        m.pins[0].slot.startup_input.as_deref(),
        Some("pending command")
    );

    ok(
        &mut m,
        SessionOp::SetPaneSession {
            pane,
            session: "late-attach".into(),
        },
    );
    assert_eq!(m.pins[0].slot.session.as_deref(), Some("late-attach"));
    assert_eq!(m.pins[0].slot.startup_input, None);
    assert!(m.sessions().any(|session| session == "late-attach"));

    ok(&mut m, SessionOp::UnpinPane { pane });
    assert_eq!(
        err(
            &mut m,
            SessionOp::SetPaneSession {
                pane,
                session: "too-late".into(),
            }
        ),
        OpError::UnknownPane(pane)
    );
}

#[test]
fn pin_strip_controls_persist_and_clamp() {
    let mut m = SessionModel::new();
    assert!(ok(&mut m, SessionOp::TogglePinStrip).persists());
    assert!(!m.pin_strip_visible);
    for _ in 0..20 {
        ok(&mut m, SessionOp::GrowPinStrip);
    }
    assert_eq!(m.pin_strip_ratio, MAX_PIN_STRIP_RATIO);
    for _ in 0..20 {
        ok(&mut m, SessionOp::ShrinkPinStrip);
    }
    assert_eq!(m.pin_strip_ratio, MIN_PIN_STRIP_RATIO);
}

#[test]
fn focus_pane_sets_the_tabs_focus_only() {
    let mut m = two_groups();
    split(&mut m, 1, Dir::Row);
    let fx = ok(&mut m, SessionOp::FocusPane { pane: 1 });
    assert_eq!(focus_of(&m).pane, 1);
    // The host persists nothing on a focus move (run.rs:27525-27597).
    assert!(!fx.persists());
    assert_eq!(fx.view.len(), 2);
    noop(&mut m, SessionOp::FocusPane { pane: 1 });
    assert_eq!(
        err(&mut m, SessionOp::FocusPane { pane: 99 }),
        OpError::UnknownPane(99)
    );
    // A pane of a background tab: its tab's remembered focus moves, the
    // shared focus does not.
    let n = m.next_pane_id();
    ok(
        &mut m,
        SessionOp::SplitPane {
            pane: 0,
            dir: Dir::Row,
            new: n,
            slot: slot(),
        },
    );
    let before = focus_of(&m);
    let fx = ok(&mut m, SessionOp::FocusPane { pane: 0 });
    assert_eq!(focus_of(&m), before);
    assert_eq!(
        fx.view,
        vec![ViewEffect::TabFocusChanged { tab: 0, pane: 0 }]
    );
}

#[test]
fn resize_moves_weight_and_reports_limits() {
    let mut m = two_groups();
    let b = split(&mut m, 1, Dir::Row);
    let fx = ok(
        &mut m,
        SessionOp::ResizePane {
            pane: 1,
            dir: Move::Right,
            drag: false,
        },
    );
    assert!(
        fx.authority.contains(&PERSIST_NOW),
        "keyboard resize persists (pane_geometry.rs:28)"
    );
    let fx = ok(
        &mut m,
        SessionOp::ResizePane {
            pane: 1,
            dir: Move::Right,
            drag: true,
        },
    );
    assert!(
        fx.authority.contains(&PERSIST_LATER),
        "a drag step is debounced"
    );
    // No border on that side, wrong axis.
    assert_eq!(
        err(
            &mut m,
            SessionOp::ResizePane {
                pane: 1,
                dir: Move::Left,
                drag: false
            }
        ),
        OpError::NoEffect(NoEffect::NoTarget)
    );
    assert_eq!(
        err(
            &mut m,
            SessionOp::ResizePane {
                pane: b,
                dir: Move::Down,
                drag: false
            }
        ),
        OpError::NoEffect(NoEffect::NoTarget)
    );
    // Repeated presses stop at the minimum share.
    let mut last = None;
    for _ in 0..40 {
        match m.apply(&SessionOp::ResizePane {
            pane: 1,
            dir: Move::Right,
            drag: false,
        }) {
            Ok(_) => {}
            Err(e) => {
                last = Some(e);
                break;
            }
        }
    }
    assert_eq!(last, Some(OpError::NoEffect(NoEffect::AtLimit)));
    assert_eq!(m.validate(), Ok(()));
    assert_eq!(
        err(
            &mut m,
            SessionOp::ResizePane {
                pane: 99,
                dir: Move::Left,
                drag: false
            }
        ),
        OpError::UnknownPane(99)
    );
}

#[test]
fn swap_exchanges_positions_without_moving_focus() {
    let mut m = two_groups();
    let b = split(&mut m, 1, Dir::Row);
    assert_eq!(focus_of(&m).pane, b);
    let fx = ok(&mut m, SessionOp::SwapPanes { a: 1, b });
    assert_eq!(tab_of(&m, 1).tree.pane_ids(), vec![b, 1]);
    assert_eq!(focus_of(&m).pane, b, "focus is untouched");
    assert!(fx.authority.contains(&PERSIST_NOW));
}

#[test]
fn swap_rejections() {
    let mut m = two_groups();
    let b = split(&mut m, 1, Dir::Row);
    assert_eq!(
        err(&mut m, SessionOp::SwapPanes { a: 1, b: 1 }),
        OpError::NoEffect(NoEffect::SamePane)
    );
    assert_eq!(
        err(&mut m, SessionOp::SwapPanes { a: 1, b: 99 }),
        OpError::UnknownPane(99)
    );
    assert_eq!(
        err(&mut m, SessionOp::SwapPanes { a: 99, b }),
        OpError::UnknownPane(99)
    );
    assert_eq!(
        err(&mut m, SessionOp::SwapPanes { a: 0, b }),
        OpError::CrossTab { a: 0, b }
    );
}

#[test]
fn swap_inside_one_stack_never_reorders_it() {
    // This used to panic in the tree. Main makes a same-stack swap a no-op
    // (one positional unit), so the tree is untouched whatever the reducer says.
    let mut m = SessionModel::new();
    let (_, tab) = add_tree_group(&mut m, "g", row(vec![leaf(0), stack(&[1, 2, 3], 1)]), 0);
    // Ok (a no-op) or a refusal are both fine; only the tree is pinned.
    let _outcome = m.apply(&SessionOp::SwapPanes { a: 1, b: 2 });
    assert_eq!(m.validate(), Ok(()));
    assert_eq!(
        m.tab(tab).unwrap().1.tree,
        row(vec![leaf(0), stack(&[1, 2, 3], 1)])
    );
}

#[test]
fn anchor_rearranges_and_rejects() {
    let mut m = two_groups();
    let b = split(&mut m, 1, Dir::Row);
    let fx = ok(
        &mut m,
        SessionOp::AnchorPane {
            dragged: 1,
            target: b,
            side: Side::Bottom,
        },
    );
    assert!(fx.authority.contains(&PERSIST_NOW));
    assert_eq!(tab_of(&m, 1).tree.pane_ids(), vec![b, 1]);
    assert_eq!(
        err(
            &mut m,
            SessionOp::AnchorPane {
                dragged: 1,
                target: 1,
                side: Side::Left
            }
        ),
        OpError::NoEffect(NoEffect::NotRearrangeable)
    );
    assert_eq!(
        err(
            &mut m,
            SessionOp::AnchorPane {
                dragged: 0,
                target: b,
                side: Side::Left
            }
        ),
        OpError::CrossTab { a: 0, b }
    );
    assert_eq!(
        err(
            &mut m,
            SessionOp::AnchorPane {
                dragged: 99,
                target: b,
                side: Side::Left
            }
        ),
        OpError::UnknownPane(99)
    );
    // The sole pane of a tab cannot be dragged anywhere.
    let mut one = two_groups();
    assert_eq!(
        err(
            &mut one,
            SessionOp::AnchorPane {
                dragged: 1,
                target: 0,
                side: Side::Left
            }
        ),
        OpError::CrossTab { a: 1, b: 0 }
    );
}

#[test]
fn stack_members_activate_and_take_focus() {
    let mut m = SessionModel::new();
    let (_, tab) = add_tree_group(&mut m, "g", row(vec![leaf(0), stack(&[1, 2], 0)]), 0);
    let fx = ok(&mut m, SessionOp::ActivateStackMember { pane: 2 });
    assert_eq!(
        m.tab(tab).unwrap().1.tree,
        row(vec![leaf(0), stack(&[1, 2], 1)])
    );
    assert_eq!(focus_of(&m).pane, 2);
    assert!(
        !fx.persists(),
        "the host persists nothing (pane_zoom.rs:281-291)"
    );
    noop(&mut m, SessionOp::ActivateStackMember { pane: 2 });
    // A pane that is not stacked: focus only, no layout change.
    let fx = ok(&mut m, SessionOp::ActivateStackMember { pane: 0 });
    assert!(
        !fx.view
            .iter()
            .any(|e| matches!(e, ViewEffect::LayoutChanged { .. }))
    );
    assert_eq!(focus_of(&m).pane, 0);
    assert_eq!(
        err(&mut m, SessionOp::ActivateStackMember { pane: 9 }),
        OpError::UnknownPane(9)
    );
}

#[test]
fn select_tab_and_activate_group() {
    let mut m = two_groups();
    let (t, _) = add_tab(&mut m, 0);
    let fx = ok(&mut m, SessionOp::SelectTab { group: 0, tab: 0 });
    assert_eq!((m.active_group, m.group(0).unwrap().active_tab), (0, 0));
    assert!(fx.authority.contains(&AuthorityEffect::PersistActive));
    noop(&mut m, SessionOp::SelectTab { group: 0, tab: 0 });
    assert_eq!(
        err(&mut m, SessionOp::SelectTab { group: 9, tab: 0 }),
        OpError::UnknownGroup(9)
    );
    assert_eq!(
        err(&mut m, SessionOp::SelectTab { group: 0, tab: 1 }),
        OpError::UnknownTab(1)
    );
    // Activating a group restores *its* active tab.
    ok(&mut m, SessionOp::SelectTab { group: 0, tab: t });
    ok(&mut m, SessionOp::ActivateGroup { group: 1 });
    ok(&mut m, SessionOp::ActivateGroup { group: 0 });
    assert_eq!(focus_of(&m).tab, t);
    noop(&mut m, SessionOp::ActivateGroup { group: 0 });
    assert_eq!(
        err(&mut m, SessionOp::ActivateGroup { group: 9 }),
        OpError::UnknownGroup(9)
    );
}

#[test]
fn renames() {
    let mut m = two_groups();
    let fx = ok(
        &mut m,
        SessionOp::RenameTab {
            tab: 1,
            title: "build".into(),
        },
    );
    assert_eq!(m.tab(1).unwrap().1.title, "build");
    assert!(fx.authority.contains(&PERSIST_NOW));
    noop(
        &mut m,
        SessionOp::RenameTab {
            tab: 1,
            title: "build".into(),
        },
    );
    assert_eq!(
        err(
            &mut m,
            SessionOp::RenameTab {
                tab: 1,
                title: String::new()
            }
        ),
        OpError::EmptyTitle
    );
    assert_eq!(
        err(
            &mut m,
            SessionOp::RenameTab {
                tab: 9,
                title: "x".into()
            }
        ),
        OpError::UnknownTab(9)
    );
    assert_eq!(
        err(
            &mut m,
            SessionOp::RenameTab {
                tab: 1,
                title: "x".repeat(MAX_TEXT_LEN + 1)
            }
        ),
        OpError::TextTooLong
    );

    // Pane names.
    ok(
        &mut m,
        SessionOp::RenamePane {
            pane: 1,
            title: Some("logs".into()),
        },
    );
    assert_eq!(tab_of(&m, 1).panes[&1].title.as_deref(), Some("logs"));
    noop(
        &mut m,
        SessionOp::RenamePane {
            pane: 1,
            title: Some("logs".into()),
        },
    );
    ok(
        &mut m,
        SessionOp::RenamePane {
            pane: 1,
            title: None,
        },
    );
    assert_eq!(tab_of(&m, 1).panes[&1].title, None);
    assert_eq!(
        err(
            &mut m,
            SessionOp::RenamePane {
                pane: 1,
                title: Some(String::new())
            }
        ),
        OpError::EmptyTitle
    );
    assert_eq!(
        err(
            &mut m,
            SessionOp::RenamePane {
                pane: 9,
                title: None
            }
        ),
        OpError::UnknownPane(9)
    );

    // Group rename, with a repoint.
    let fx = ok(
        &mut m,
        SessionOp::RenameGroup {
            group: 1,
            name: "app/renamed".into(),
            path: Some("/new".into()),
        },
    );
    assert_eq!(
        (
            m.group(1).unwrap().name.as_str(),
            m.group(1).unwrap().path.as_str()
        ),
        ("app/renamed", "/new")
    );
    assert!(fx.view.contains(&ViewEffect::GroupsChanged));
    noop(
        &mut m,
        SessionOp::RenameGroup {
            group: 1,
            name: "app/renamed".into(),
            path: None,
        },
    );
    assert_eq!(
        err(
            &mut m,
            SessionOp::RenameGroup {
                group: 1,
                name: "app/home".into(),
                path: None
            }
        ),
        OpError::DuplicateGroupName("app/home".into())
    );
    assert_eq!(
        err(
            &mut m,
            SessionOp::RenameGroup {
                group: 1,
                name: String::new(),
                path: None
            }
        ),
        OpError::EmptyTitle
    );
    assert_eq!(
        err(
            &mut m,
            SessionOp::RenameGroup {
                group: 9,
                name: "x".into(),
                path: None
            }
        ),
        OpError::UnknownGroup(9)
    );
}

#[test]
fn reorder_groups_keeps_the_active_group() {
    let mut m = two_groups();
    add_group(&mut m, "app/third", GroupKind::Branch);
    ok(&mut m, SessionOp::ActivateGroup { group: 1 });
    ok(
        &mut m,
        SessionOp::ReorderGroups {
            order: vec![2, 1, 0],
        },
    );
    assert_eq!(
        m.groups.iter().map(|g| g.id).collect::<Vec<_>>(),
        vec![2, 1, 0]
    );
    assert_eq!(
        m.active().map(|g| g.id),
        Some(1),
        "the same group stays active"
    );
    noop(
        &mut m,
        SessionOp::ReorderGroups {
            order: vec![2, 1, 0],
        },
    );
    for bad in [vec![0, 1], vec![0, 1, 1], vec![0, 1, 9], vec![0, 1, 2, 2]] {
        assert_eq!(
            err(&mut m, SessionOp::ReorderGroups { order: bad }),
            OpError::BadOrder
        );
    }
}

#[test]
fn a_creation_placeholder_materializes_nothing_until_it_finishes() {
    let mut m = two_groups();
    let (g, t, p) = (m.next_group_id(), m.next_tab_id(), m.next_pane_id());
    let mut group = Group::new(
        g,
        "app/new",
        GroupKind::Branch,
        "/not/yet",
        Tab::single(t, "1", p, slot()),
    );
    group.creating = true;
    let fx = ok(
        &mut m,
        SessionOp::AddGroup {
            group,
            activate: true,
        },
    );
    assert!(
        fx.spawned().is_empty(),
        "creating.rs:81-86: no process until creation finishes"
    );
    let fx = ok(
        &mut m,
        SessionOp::SetGroupCreating {
            group: g,
            creating: false,
        },
    );
    assert_eq!(fx.spawned(), vec![p]);
    noop(
        &mut m,
        SessionOp::SetGroupCreating {
            group: g,
            creating: false,
        },
    );
    assert_eq!(
        err(
            &mut m,
            SessionOp::SetGroupCreating {
                group: 9,
                creating: true
            }
        ),
        OpError::UnknownGroup(9)
    );
}

#[test]
fn pane_session_is_attached_once_and_never_replaced() {
    let mut m = two_groups();
    let b = split(&mut m, 1, Dir::Row);
    let fx = ok(
        &mut m,
        SessionOp::SetPaneSession {
            pane: b,
            session: "new".into(),
        },
    );
    assert_eq!(tab_of(&m, b).panes[&b].session.as_deref(), Some("new"));
    assert!(fx.view.is_empty() && fx.authority == vec![PERSIST_LATER]);
    noop(
        &mut m,
        SessionOp::SetPaneSession {
            pane: b,
            session: "new".into(),
        },
    );
    // A different session on a pane that has one would leak the old process.
    assert_eq!(
        err(
            &mut m,
            SessionOp::SetPaneSession {
                pane: b,
                session: "other".into()
            }
        ),
        OpError::SessionConflict(b)
    );
    // Another pane's session cannot be claimed.
    let c = split(&mut m, b, Dir::Col);
    assert_eq!(
        err(
            &mut m,
            SessionOp::SetPaneSession {
                pane: c,
                session: "new".into()
            }
        ),
        OpError::SessionInUse("new".into())
    );
    assert_eq!(
        err(
            &mut m,
            SessionOp::SetPaneSession {
                pane: 99,
                session: "x".into()
            }
        ),
        OpError::UnknownPane(99)
    );
    // A spawn result consumes the one-shot startup input.
    let d = m.next_pane_id();
    ok(
        &mut m,
        SessionOp::SplitPane {
            pane: c,
            dir: Dir::Col,
            new: d,
            slot: PaneSlot {
                startup_input: Some("make".into()),
                ..slot()
            },
        },
    );
    assert_eq!(
        tab_of(&m, d).panes[&d].startup_input.as_deref(),
        Some("make")
    );
    ok(
        &mut m,
        SessionOp::SetPaneSession {
            pane: d,
            session: "d".into(),
        },
    );
    assert_eq!(tab_of(&m, d).panes[&d].startup_input, None);
}

#[test]
fn apply_layout_replaces_the_tree_and_diffs_the_panes() {
    let mut m = two_groups();
    let b = split(&mut m, 1, Dir::Row);
    ok(
        &mut m,
        SessionOp::SetPaneSession {
            pane: b,
            session: "sb".into(),
        },
    );
    let n = m.next_pane_id();
    // Keep pane 1 (and its session s1), drop b, add n.
    let fx = ok(&mut m, layout(1, row(vec![leaf(1), leaf(n)]), n));
    assert_eq!(fx.released(), vec![b], "only the dropped pane");
    assert_eq!(fx.spawned(), vec![n], "only the new pane");
    assert_eq!(
        tab_of(&m, 1).panes[&1].session.as_deref(),
        Some("s1"),
        "a kept pane keeps its process"
    );
    assert_eq!(focus_of(&m).pane, n);
    assert!(fx.authority.contains(&PERSIST_NOW));
    // The same layout again: nothing to do.
    noop(&mut m, layout(1, row(vec![leaf(1), leaf(n)]), n));
    // A slot may carry the command to type into the fresh shell (host
    // apply_layout_to_active_tab writes `{c}\\n` into each new shell).
    let k = m.next_pane_id();
    let mut op = layout(1, row(vec![leaf(1), leaf(k)]), 1);
    if let SessionOp::ApplyLayout { panes, .. } = &mut op {
        panes.insert(
            k,
            PaneSlot {
                startup_input: Some("htop".into()),
                ..slot()
            },
        );
    }
    ok(&mut m, op);
    assert_eq!(
        tab_of(&m, k).panes[&k].startup_input.as_deref(),
        Some("htop")
    );
}

#[test]
fn apply_layout_rejections() {
    let mut m = two_groups();
    let b = split(&mut m, 1, Dir::Row);
    let n = m.next_pane_id();
    let panes = |ids: &[u32]| {
        ids.iter()
            .map(|p| (*p, slot()))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let al = |tab, tree, panes, focused| SessionOp::ApplyLayout {
        tab,
        tree,
        panes,
        focused,
    };
    assert_eq!(err(&mut m, layout(9, leaf(1), 1)), OpError::UnknownTab(9));
    assert_eq!(
        err(&mut m, al(1, row(vec![leaf(1), leaf(1)]), panes(&[1]), 1)),
        OpError::Malformed(Violation::MalformedTree {
            tab: 1,
            fault: TreeFault::DuplicateLeaf(1)
        })
    );
    assert_eq!(
        err(&mut m, al(1, leaf(1), panes(&[]), 1)),
        OpError::Malformed(Violation::LeafWithoutSlot { tab: 1, pane: 1 })
    );
    assert_eq!(
        err(&mut m, al(1, leaf(1), panes(&[1, b]), 1)),
        OpError::Malformed(Violation::SlotWithoutLeaf { tab: 1, pane: b })
    );
    assert_eq!(
        err(&mut m, al(1, leaf(1), panes(&[1]), 7)),
        OpError::Malformed(Violation::FocusNotLive { tab: 1, pane: 7 })
    );
    let ids: Vec<u32> = (n..n + MAX_PANES_PER_TAB as u32 + 1).collect();
    assert_eq!(
        err(&mut m, al(1, stack(&ids, 0), panes(&ids), n)),
        OpError::PaneLimit { tab: 1 }
    );
    // A new pane must be the next id; a pane of another tab cannot be adopted.
    assert!(matches!(
        err(&mut m, layout(1, row(vec![leaf(1), leaf(n + 5)]), 1)),
        OpError::IdNotFresh {
            kind: IdKind::Pane,
            ..
        }
    ));
    assert!(matches!(
        err(&mut m, layout(1, row(vec![leaf(1), leaf(0)]), 1)),
        OpError::IdNotFresh {
            kind: IdKind::Pane,
            ..
        }
    ));
    // A kept pane may not be handed a different session; a new one may not
    // take a session in use.
    let mut op = layout(1, leaf(1), 1);
    if let SessionOp::ApplyLayout { panes, .. } = &mut op {
        panes.insert(1, live("other"));
    }
    assert_eq!(err(&mut m, op), OpError::SessionConflict(1));
    let mut op = layout(1, row(vec![leaf(1), leaf(n)]), 1);
    if let SessionOp::ApplyLayout { panes, .. } = &mut op {
        panes.insert(n, live("s0"));
    }
    assert_eq!(err(&mut m, op), OpError::SessionInUse("s0".into()));
}

#[test]
fn respawn_replaces_a_dead_panes_session_in_place() {
    // Host: the sole pane of a tab exits unexpectedly, `replace_single_dead_center_pane`
    // (panes.rs:1660-1673) swaps in a fresh shell in the same leaf.
    let mut m = two_groups();
    let fx = ok(&mut m, SessionOp::RespawnPane { pane: 1 });
    assert_eq!(tab_of(&m, 1).panes[&1].session, None);
    assert_eq!(
        fx.authority
            .iter()
            .filter(|e| matches!(e, AuthorityEffect::Spawn { .. }))
            .count(),
        1
    );
    assert_eq!(
        fx.authority
            .iter()
            .find(|e| matches!(e, AuthorityEffect::Release { .. })),
        Some(&AuthorityEffect::Release {
            pane: 1,
            session: Some("s1".into()),
            mode: ReleaseMode::Kill
        })
    );
    // Nothing to throw away: not a change. Unknown pane: error.
    noop(&mut m, SessionOp::RespawnPane { pane: 1 });
    assert_eq!(
        err(&mut m, SessionOp::RespawnPane { pane: 99 }),
        OpError::UnknownPane(99)
    );
}

#[test]
fn the_revision_moves_exactly_when_the_model_changes() {
    let mut m = two_groups();
    let rev = m.rev;
    noop(&mut m, SessionOp::ActivateGroup { group: 1 });
    assert_eq!(m.rev, rev);
    err(&mut m, SessionOp::ActivateGroup { group: 9 });
    assert_eq!(m.rev, rev);
    ok(&mut m, SessionOp::ActivateGroup { group: 0 });
    assert_eq!(m.rev, rev + 1);
    // At the top of the counter an op is refused rather than wrapping.
    m.rev = u64::MAX;
    assert_eq!(
        err(&mut m, SessionOp::ActivateGroup { group: 1 }),
        OpError::RevisionExhausted
    );
}
