//! Id minting, placeholder resolution and session ownership.

use std::collections::BTreeMap;

use crate::center::Dir;

use super::*;

fn origin(client: ClientId, seq: u64) -> OpOrigin {
    OpOrigin { client, seq }
}

fn request(client: ClientId, seq: u64, op: SessionOp) -> OpRequest {
    OpRequest {
        origin: origin(client, seq),
        base_rev: 0,
        op,
    }
}

fn split_op(pane: PaneId, new: PaneId) -> SessionOp {
    SessionOp::SplitPane {
        pane,
        dir: Dir::Row,
        new,
        slot: slot(),
    }
}

#[test]
fn a_hostile_id_cannot_exhaust_the_id_space() {
    // P1: `SplitPane { new: u32::MAX - 1 }` used to raise the counter to
    // `u32::MAX`, after which no pane could ever be added.
    let mut m = two_groups();
    for new in [u32::MAX - 1, LOCAL_ID_BASE, LOCAL_ID_BASE + 7] {
        assert_eq!(
            err(&mut m, split_op(1, new)),
            OpError::UnresolvedId {
                kind: IdKind::Pane,
                id: new
            }
        );
    }
    assert_eq!(
        err(&mut m, split_op(1, u32::MAX)),
        OpError::ReservedId {
            kind: IdKind::Pane,
            id: u32::MAX
        }
    );
    // A real id that skips ahead is refused too: ids are exactly sequential.
    let next = m.next_pane_id();
    assert!(matches!(
        err(&mut m, split_op(1, next + 1)),
        OpError::IdNotFresh { kind: IdKind::Pane, id, next: n } if (id, n) == (next + 1, next)
    ));
    assert_eq!(m.next_pane_id(), next, "the counter never moved");
    split(&mut m, 1, Dir::Row);
}

#[test]
fn the_real_id_space_ends_before_the_placeholder_range() {
    let mut m = two_groups();
    m.next_pane = LOCAL_ID_BASE - 1;
    let last = LOCAL_ID_BASE - 1;
    ok(&mut m, split_op(1, last));
    assert_eq!(m.next_pane, LOCAL_ID_BASE);
    assert_eq!(
        err(&mut m, split_op(1, 5)),
        OpError::IdSpaceExhausted(IdKind::Pane)
    );
    assert_eq!(m.validate(), Ok(()));
}

#[test]
fn counters_never_wrap_on_adoption() {
    // P2: `adopt_group` did `next_pane += 1` unchecked.
    let mut m = two_groups();
    m.next_pane = LOCAL_ID_BASE - 1;
    let mut group = Group::new(
        0,
        "adopted",
        GroupKind::Branch,
        "/a",
        Tab::single(0, "1", 0, slot()),
    );
    group.tabs[0].tree = row(vec![leaf(0), leaf(1)]);
    group.tabs[0].panes.insert(1, slot());
    assert_eq!(
        m.adopt_group_op(group, false),
        Err(OpError::IdSpaceExhausted(IdKind::Pane))
    );
    let mut m = two_groups();
    m.next_group = LOCAL_ID_BASE;
    assert_eq!(
        m.adopt_group_op(Group::default(), false),
        Err(OpError::IdSpaceExhausted(IdKind::Group))
    );
}

#[test]
fn resolve_numbers_placeholders_and_binds_only_on_success() {
    let mut m = two_groups();
    let mut ids = ClientIds::new();
    let l = LOCAL_ID_BASE;
    let applied = m
        .apply_request(&mut ids, &request(7, 1, split_op(1, l)))
        .unwrap();
    let Reply::Delta(delta) = applied.reply else {
        panic!("a split changes the model")
    };
    // The resolved op carries the real id, so followers replay deterministically.
    assert_eq!(delta.op, split_op(1, 2));
    assert_eq!(delta.origin, Some(origin(7, 1)));
    assert_eq!(
        delta.ids,
        vec![IdBinding {
            kind: IdKind::Pane,
            local: l,
            id: 2
        }]
    );
    assert_eq!(ids.real(l), Some(2));
    assert_eq!((delta.base_rev, delta.rev), (m.rev - 1, m.rev));

    // A later op of the same client may name the placeholder.
    let focus = SessionOp::FocusPane { pane: l };
    let applied = m
        .apply_request(&mut ids, &request(7, 2, SessionOp::FocusPane { pane: 1 }))
        .unwrap();
    assert!(matches!(applied.reply, Reply::Delta(_)));
    let applied = m.apply_request(&mut ids, &request(7, 3, focus)).unwrap();
    let Reply::Delta(d) = applied.reply else {
        panic!()
    };
    assert_eq!(d.op, SessionOp::FocusPane { pane: 2 });

    // A rejected op leaves no binding behind.
    let rev = m.rev;
    let rejected = m
        .apply_request(&mut ids, &request(7, 4, split_op(99, l + 1)))
        .unwrap_err();
    assert_eq!(
        rejected,
        Rejected {
            origin: origin(7, 4),
            error: OpError::UnknownPane(99)
        }
    );
    assert_eq!((m.rev, ids.real(l + 1)), (rev, None));

    // An op that changes nothing is an Ack, not a delta.
    let applied = m
        .apply_request(&mut ids, &request(7, 5, SessionOp::FocusPane { pane: 2 }))
        .unwrap();
    assert_eq!(applied.effects, Effects::default());
    assert_eq!(
        applied.reply,
        Reply::Ack(Ack {
            origin: origin(7, 5),
            rev: m.rev,
            ids: vec![]
        })
    );
}

#[test]
fn two_clients_minting_the_same_placeholder_get_different_panes() {
    // Both clients read the same counters and, optimistically, both showed
    // "pane N". With authority-minted ids the authority numbers them in
    // arrival order, so keystrokes can never be routed into each other's pane.
    let mut m = two_groups();
    let (mut a, mut b) = (ClientIds::new(), ClientIds::new());
    let l = LOCAL_ID_BASE;
    m.apply_request(&mut a, &request(1, 1, split_op(1, l)))
        .unwrap();
    m.apply_request(&mut b, &request(2, 1, split_op(1, l)))
        .unwrap();
    assert_eq!((a.real(l), b.real(l)), (Some(2), Some(3)));
    assert_ne!(a.real(l), b.real(l));
    assert_eq!(tab_of(&m, 1).panes.len(), 3);
    assert_eq!(m.validate(), Ok(()));
}

#[test]
fn resolve_refuses_what_a_client_must_not_send() {
    let m = two_groups();
    let ids = ClientIds::new();
    let l = LOCAL_ID_BASE;
    // Real id where a new one belongs.
    assert_eq!(
        ids.resolve(&m, &split_op(1, 2)),
        Err(OpError::NotLocalId {
            kind: IdKind::Pane,
            id: 2
        })
    );
    // The reserved id.
    assert_eq!(
        ids.resolve(&m, &split_op(1, u32::MAX)),
        Err(OpError::ReservedId {
            kind: IdKind::Pane,
            id: u32::MAX
        })
    );
    // A placeholder nothing introduced.
    assert_eq!(
        ids.resolve(&m, &SessionOp::FocusPane { pane: l }),
        Err(OpError::UnknownLocalId(l))
    );
    // Naming a daemon session: only the authority attaches them.
    let hijack = SessionOp::SplitPane {
        pane: 1,
        dir: Dir::Row,
        new: l,
        slot: live("s0"),
    };
    assert_eq!(ids.resolve(&m, &hijack), Err(OpError::AuthorityOnly));
    assert_eq!(
        ids.resolve(
            &m,
            &SessionOp::SetPaneSession {
                pane: 1,
                session: "s0".into()
            }
        ),
        Err(OpError::AuthorityOnly)
    );
    // A placeholder used twice as new.
    let mut m = two_groups();
    let mut ids = ClientIds::new();
    m.apply_request(&mut ids, &request(1, 1, split_op(1, l)))
        .unwrap();
    assert_eq!(
        ids.resolve(&m, &split_op(1, l)),
        Err(OpError::LocalIdReused(l))
    );
    // The reducer itself still enforces freshness on the resolved op.
    assert_eq!(m.validate(), Ok(()));
}

#[test]
fn resolve_numbers_a_whole_group_consecutively() {
    let mut m = two_groups();
    let mut ids = ClientIds::new();
    let l = LOCAL_ID_BASE;
    let mut group = Group::new(
        l,
        "app/new",
        GroupKind::Branch,
        "/n",
        Tab::single(l + 1, "1", l + 2, slot()),
    );
    group.tabs.push(Tab::single(l + 3, "2", l + 4, slot()));
    let applied = m
        .apply_request(
            &mut ids,
            &request(
                1,
                1,
                SessionOp::AddGroup {
                    group,
                    activate: false,
                },
            ),
        )
        .unwrap();
    let Reply::Delta(d) = applied.reply else {
        panic!()
    };
    let SessionOp::AddGroup { group, activate } = d.op else {
        panic!()
    };
    assert!(!activate);
    assert_eq!(group.id, 2);
    assert_eq!(
        group.tabs.iter().map(|t| t.id).collect::<Vec<_>>(),
        vec![2, 3]
    );
    assert_eq!(
        group
            .tabs
            .iter()
            .map(|t| (t.focused, t.tree.pane_ids()))
            .collect::<Vec<_>>(),
        vec![(2, vec![2]), (3, vec![3])]
    );
    assert_eq!(d.ids.len(), 5);
    assert_eq!(m.active_group, 1, "a background add keeps the active group");
}

#[test]
fn resolve_keeps_real_panes_in_a_layout_and_numbers_new_ones() {
    let mut m = two_groups();
    let mut ids = ClientIds::new();
    let l = LOCAL_ID_BASE;
    let op = layout(1, row(vec![leaf(1), leaf(l)]), l);
    let applied = m.apply_request(&mut ids, &request(1, 1, op)).unwrap();
    let Reply::Delta(d) = applied.reply else {
        panic!()
    };
    assert_eq!(
        d.ids,
        vec![IdBinding {
            kind: IdKind::Pane,
            local: l,
            id: 2
        }]
    );
    assert_eq!(tab_of(&m, 1).tree.pane_ids(), vec![1, 2]);
    assert_eq!(focus_of(&m).pane, 2);
    // A layout naming a real pane the tab does not hold is a forged id.
    let forged = layout(1, row(vec![leaf(1), leaf(40)]), 1);
    assert_eq!(
        ids.resolve(&m, &forged),
        Err(OpError::NotLocalId {
            kind: IdKind::Pane,
            id: 40
        })
    );
    // A later layout can keep a pane through its old placeholder.
    let l2 = l + 1;
    let again = layout(1, row(vec![leaf(l), leaf(l2)]), l2);
    let (resolved, bindings) = ids.resolve(&m, &again).unwrap();
    assert_eq!(
        bindings,
        vec![IdBinding {
            kind: IdKind::Pane,
            local: l2,
            id: 3
        }]
    );
    assert!(
        matches!(&resolved, SessionOp::ApplyLayout { tree, .. } if tree.pane_ids() == vec![2, 3])
    );
}

#[test]
fn resolve_stops_when_the_real_id_space_is_used_up() {
    let mut m = two_groups();
    m.next_pane = LOCAL_ID_BASE;
    assert_eq!(
        ClientIds::new().resolve(&m, &split_op(1, LOCAL_ID_BASE)),
        Err(OpError::IdSpaceExhausted(IdKind::Pane))
    );
}

#[test]
fn bindings_for_gone_ids_are_pruned() {
    let m = two_groups();
    let mut ids = ClientIds::new();
    let dead: Vec<IdBinding> = (0..3000)
        .map(|i| IdBinding {
            kind: IdKind::Pane,
            local: LOCAL_ID_BASE + i,
            id: 5000 + i,
        })
        .collect();
    ids.bind(&m, &dead);
    assert!(ids.is_empty(), "none of those panes exists: {}", ids.len());
    let live = vec![IdBinding {
        kind: IdKind::Group,
        local: LOCAL_ID_BASE,
        id: 1,
    }];
    ids.bind(&m, &live);
    assert_eq!(ids.len(), 1);
}

#[test]
fn a_session_belongs_to_one_pane() {
    // P4/P5: nothing used to stop two panes sharing a session, so closing
    // either killed the other's process; and several ops dropped a session
    // without releasing it.
    let mut m = two_groups();
    let b = split(&mut m, 1, Dir::Row);
    assert_eq!(
        err(
            &mut m,
            SessionOp::SetPaneSession {
                pane: b,
                session: "s1".into()
            }
        ),
        OpError::SessionInUse("s1".into())
    );
    // No op replaces a live session in place: replacing needs RespawnPane,
    // which releases the old one.
    assert_eq!(
        err(
            &mut m,
            SessionOp::SetPaneSession {
                pane: 1,
                session: "x".into()
            }
        ),
        OpError::SessionConflict(1)
    );
    let fx = ok(&mut m, SessionOp::RespawnPane { pane: 1 });
    assert_eq!(fx.released(), vec![1]);
    // An apply-layout that drops a pane releases it; one that keeps it keeps it.
    ok(
        &mut m,
        SessionOp::SetPaneSession {
            pane: b,
            session: "sb".into(),
        },
    );
    let fx = ok(&mut m, layout(1, leaf(1), 1));
    assert_eq!(fx.released(), vec![b]);
    // Every session that leaves the model leaves through a Release.
    let (g, _, _) = add_group(&mut m, "x", GroupKind::Branch);
    let fx = ok(
        &mut m,
        SessionOp::CloseGroup {
            group: g,
            mode: ReleaseMode::Kill,
        },
    );
    assert_eq!(fx.released().len(), 1);
}

#[test]
fn ids_round_trip_through_the_wire_forms() {
    let b = IdBinding {
        kind: IdKind::Tab,
        local: LOCAL_ID_BASE,
        id: 4,
    };
    assert_eq!(
        serde_json::from_str::<IdBinding>(&serde_json::to_string(&b).unwrap()).unwrap(),
        b
    );
    assert!(is_local_id(LOCAL_ID_BASE) && is_local_id(u32::MAX) && !is_local_id(LOCAL_ID_BASE - 1));
    let m: BTreeMap<u32, u32> = BTreeMap::new();
    assert!(m.is_empty());
}
