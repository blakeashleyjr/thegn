//! Effects: lazy materialization, persist cadence, kill versus detach.

use std::collections::BTreeSet;

use crate::center::{Dir, Move, Side};

use super::*;

/// A group of `shape.len()` tabs, tab `i` holding `shape[i]` panes in a row,
/// numbered from the model's counters, no sessions: a freshly resurrected
/// group whose panes are all dormant.
fn dormant_group(m: &SessionModel, name: &str, shape: &[usize]) -> Group {
    let (mut tab, mut pane) = (m.next_tab_id(), m.next_pane_id());
    let mut tabs = Vec::new();
    for n in shape {
        let ids: Vec<PaneId> = (pane..pane + *n as u32).collect();
        pane += *n as u32;
        let tree = if ids.len() == 1 {
            leaf(ids[0])
        } else {
            row(ids.iter().copied().map(leaf).collect())
        };
        tabs.push(Tab {
            id: tab,
            title: (tabs.len() + 1).to_string(),
            tree,
            focused: ids[0],
            panes: ids.iter().map(|p| (*p, slot())).collect(),
        });
        tab += 1;
    }
    let first = tabs.remove(0);
    let mut g = Group::new(m.next_group_id(), name, GroupKind::Branch, "/g", first);
    g.tabs.extend(tabs);
    g
}

fn panes_of(tab: &Tab) -> BTreeSet<PaneId> {
    tab.panes.keys().copied().collect()
}

fn spawned(fx: &Effects) -> BTreeSet<PaneId> {
    fx.spawned().into_iter().collect()
}

#[test]
fn d1_activating_a_group_materializes_its_shown_tab_and_neighbour() {
    // `panes.rs:1533-1578` `prewarm_requests`: the active tab materializes,
    // plus a radius of 1 (`PREWARM_RADIUS`) — the sibling tabs of the active
    // worktree and each neighbouring worktree's remembered tab.
    // Review scenario A: g1 active, g2 adopted from the DB (3 tabs, 5 panes).
    let mut m = SessionModel::new();
    add_group(&mut m, "g0", GroupKind::Home);
    add_group(&mut m, "g1", GroupKind::Branch);
    ok(&mut m, SessionOp::ActivateGroup { group: 0 });
    let adopted = dormant_group(&m, "g2", &[2, 2, 1]);
    let tabs: Vec<BTreeSet<PaneId>> = adopted.tabs.iter().map(panes_of).collect();
    let g2 = adopted.id;
    let op = m.adopt_group_op(adopted, false).unwrap();
    let fx = ok(&mut m, op);
    assert!(
        fx.spawned().is_empty(),
        "a warm adoption spawns nothing (session.rs:966-979)"
    );
    // g2 is two groups from the active one: nothing yet. Activate it.
    let fx = ok(&mut m, SessionOp::ActivateGroup { group: g2 });
    // Its active tab (0) and the tab beside it (1) — not the far tab (2).
    let want: BTreeSet<PaneId> = tabs[0].iter().chain(&tabs[1]).copied().collect();
    let got = spawned(&fx);
    // Remap: adoption renumbered the panes, so compare by tab position.
    let g = m.group(g2).unwrap();
    let want_now: BTreeSet<PaneId> = panes_of(&g.tabs[0])
        .union(&panes_of(&g.tabs[1]))
        .copied()
        .collect();
    assert_eq!(got, want_now);
    assert_eq!(got.len(), want.len());
    assert!(panes_of(&g.tabs[2]).is_disjoint(&got));
}

#[test]
fn d1_a_background_group_spawns_nothing_beyond_the_prewarm_radius() {
    let mut m = SessionModel::new();
    add_group(&mut m, "g0", GroupKind::Home);
    // An adjacent group is a neighbour: its remembered tab is prewarmed.
    let g1 = dormant_group(&m, "g1", &[1]);
    let p1 = g1.tabs[0].first_pane().unwrap();
    let fx = ok(
        &mut m,
        SessionOp::AddGroup {
            group: g1,
            activate: false,
        },
    );
    assert_eq!(fx.spawned(), vec![p1]);
    // Two groups away: nothing, and the active group is unchanged.
    let g2 = dormant_group(&m, "g2", &[2]);
    let fx = ok(
        &mut m,
        SessionOp::AddGroup {
            group: g2,
            activate: false,
        },
    );
    assert!(fx.spawned().is_empty());
    assert_eq!(m.active_group, 0);
}

#[test]
fn d1_a_creation_placeholder_spawns_nothing_even_when_shown() {
    // `creating.rs:81-86`: a worktree under construction has no directory.
    let mut m = SessionModel::new();
    add_group(&mut m, "g0", GroupKind::Home);
    let mut g = dormant_group(&m, "g1", &[1]);
    g.creating = true;
    let fx = ok(
        &mut m,
        SessionOp::AddGroup {
            group: g,
            activate: true,
        },
    );
    assert!(fx.spawned().is_empty());
    assert!(
        m.materialize_plan().iter().all(|t| t.group != 1),
        "and the plan agrees"
    );
}

#[test]
fn d1_selecting_a_tab_materializes_the_tab_it_reveals() {
    let mut m = SessionModel::new();
    let g = dormant_group(&m, "g", &[1, 1, 1, 1, 1]);
    let tab_panes: Vec<PaneId> = g.tabs.iter().map(|t| t.first_pane().unwrap()).collect();
    let tab_ids: Vec<TabId> = g.tabs.iter().map(|t| t.id).collect();
    let fx = ok(
        &mut m,
        SessionOp::AddGroup {
            group: g,
            activate: true,
        },
    );
    // Shown tab 0 and its neighbour 1.
    assert_eq!(spawned(&fx), BTreeSet::from([tab_panes[0], tab_panes[1]]));
    // Revealing tab 2 newly needs tab 2 and its new neighbour 3 (tab 1 was
    // already a neighbour).
    let fx = ok(
        &mut m,
        SessionOp::SelectTab {
            group: 0,
            tab: tab_ids[2],
        },
    );
    assert_eq!(spawned(&fx), BTreeSet::from([tab_panes[2], tab_panes[3]]));
    // Tab 4 was never near: still dormant.
    assert!(m.materialize_plan().iter().all(|t| t.pane != tab_panes[4]));
}

#[test]
fn the_materialize_plan_is_pure_and_matches_the_hosts_neighbourhood() {
    let mut m = SessionModel::new();
    add_group(&mut m, "g0", GroupKind::Home);
    for name in ["g1", "g2", "g3"] {
        let g = dormant_group(&m, name, &[1, 1, 1]);
        ok(
            &mut m,
            SessionOp::AddGroup {
                group: g,
                activate: false,
            },
        );
    }
    ok(&mut m, SessionOp::ActivateGroup { group: 2 });
    let plan = m.materialize_plan();
    assert_eq!(plan, m.materialize_plan(), "pure");
    // Active group 2: its tab 0 and tab 1; groups 1 and 3: their active tab.
    let per_group = |g: GroupId| plan.iter().filter(|t| t.group == g).count();
    assert_eq!(
        (per_group(0), per_group(1), per_group(2), per_group(3)),
        (0, 1, 2, 1)
    );
    // A stale active tab index is clamped, as the host's getters do.
    let mut stale = m.clone();
    stale.groups[2].active_tab = 99;
    assert!(stale.materialize_plan().iter().any(|t| t.group == 2));
    // No groups, nothing to do.
    assert!(SessionModel::new().materialize_plan().is_empty());
}

fn persist_of(fx: &Effects) -> Vec<AuthorityEffect> {
    fx.authority
        .iter()
        .filter(|e| {
            matches!(
                e,
                AuthorityEffect::PersistLayout { .. } | AuthorityEffect::PersistActive
            )
        })
        .cloned()
        .collect()
}

#[test]
fn d8_persist_cadence_matches_the_host_op_by_op() {
    const NOW: AuthorityEffect = AuthorityEffect::PersistLayout {
        when: PersistWhen::Now,
    };
    const LATER: AuthorityEffect = AuthorityEffect::PersistLayout {
        when: PersistWhen::Debounced,
    };
    // Two groups; group 1 holds `Row[1, 2]` (focus 2) and a stacked tab.
    let fixture = || {
        let mut m = two_groups();
        split(&mut m, 1, Dir::Row);
        m
    };
    let cases: Vec<(&str, SessionOp, Vec<AuthorityEffect>)> = vec![
        // `run.rs:27525-27597`: a focus move persists nothing.
        ("focus", SessionOp::FocusPane { pane: 1 }, vec![]),
        // `pane_zoom.rs:281-291`: nothing.
        (
            "stack member",
            SessionOp::ActivateStackMember { pane: 1 },
            vec![],
        ),
        // `run.rs:27161-27201` new-pane: nothing synchronous; reaches the DB
        // with a later full persist -> a coalesced write here.
        (
            "split",
            SessionOp::SplitPane {
                pane: 1,
                dir: Dir::Col,
                new: 3,
                slot: slot(),
            },
            vec![LATER],
        ),
        // `run.rs:28052-28075` new tab: likewise.
        (
            "new tab",
            SessionOp::AddTab {
                group: 1,
                tab: 2,
                pane: 3,
                title: None,
                slot: slot(),
            },
            vec![LATER],
        ),
        // `pane_geometry.rs:28`: keyboard resize persists on `Resized`.
        (
            "resize",
            SessionOp::ResizePane {
                pane: 1,
                dir: Move::Right,
                drag: false,
            },
            vec![NOW],
        ),
        // `run.rs:17503-17514`: a border drag persists once, on release.
        (
            "drag step",
            SessionOp::ResizePane {
                pane: 1,
                dir: Move::Right,
                drag: true,
            },
            vec![LATER],
        ),
        // `pane_geometry.rs:66`: keyboard swap persists.
        ("swap", SessionOp::SwapPanes { a: 1, b: 2 }, vec![NOW]),
        // `run.rs:17555`: a committed drag swap/anchor persists.
        (
            "anchor",
            SessionOp::AnchorPane {
                dragged: 1,
                target: 2,
                side: Side::Bottom,
            },
            vec![NOW],
        ),
        // `close.rs:36-48`: close-pane persists (cached variant).
        ("close pane", SessionOp::ClosePane { pane: 2 }, vec![NOW]),
        // `run.rs:6791` `persist_active_focus`: a worktree/tab switch writes
        // only the active pointer.
        (
            "select tab",
            SessionOp::SelectTab { group: 0, tab: 0 },
            vec![AuthorityEffect::PersistActive],
        ),
        (
            "activate group",
            SessionOp::ActivateGroup { group: 0 },
            vec![AuthorityEffect::PersistActive],
        ),
    ];
    for (name, op, want) in cases {
        let mut m = fixture();
        let fx = ok(&mut m, op);
        assert_eq!(persist_of(&fx), want, "{name}");
    }
}

#[test]
fn d8_a_drag_motion_stream_never_asks_for_an_immediate_write() {
    let mut m = two_groups();
    split(&mut m, 1, Dir::Row);
    let mut writes_now = 0;
    let mut steps = 0;
    for i in 0..30 {
        let mv = if i % 2 == 0 { Move::Right } else { Move::Left };
        if let Ok(fx) = m.apply(&SessionOp::ResizePane {
            pane: 1,
            dir: mv,
            drag: true,
        }) {
            steps += 1;
            writes_now += persist_of(&fx)
                .iter()
                .filter(|e| {
                    **e == AuthorityEffect::PersistLayout {
                        when: PersistWhen::Now,
                    }
                })
                .count();
        }
    }
    assert!(steps > 5);
    assert_eq!(writes_now, 0);
}

#[test]
fn d13_close_group_can_park_instead_of_kill() {
    // `workspace_pool.rs`: parking a workspace keeps its panes alive.
    let mut m = two_groups();
    let fx = ok(
        &mut m,
        SessionOp::CloseGroup {
            group: 0,
            mode: ReleaseMode::Detach,
        },
    );
    assert!(matches!(
        fx.authority.first(),
        Some(AuthorityEffect::Release {
            mode: ReleaseMode::Detach,
            ..
        })
    ));
    let fx = ok(
        &mut m,
        SessionOp::CloseGroup {
            group: 1,
            mode: ReleaseMode::Kill,
        },
    );
    assert!(matches!(
        fx.authority.first(),
        Some(AuthorityEffect::Release {
            mode: ReleaseMode::Kill,
            ..
        })
    ));
}

#[test]
fn effects_are_empty_exactly_when_nothing_changed() {
    let mut m = two_groups();
    let fx = ok(&mut m, SessionOp::ActivateGroup { group: 0 });
    assert!(!fx.is_empty());
    assert!(fx.persists());
    assert_eq!(Effects::default().spawned(), Vec::<PaneId>::new());
    assert!(!Effects::default().persists());
    assert!(Effects::default().is_empty());
    // A change that only the authority cares about is still a change.
    let b = split(&mut m, 1, Dir::Row);
    let fx = ok(
        &mut m,
        SessionOp::SetPaneSession {
            pane: b,
            session: "x".into(),
        },
    );
    assert!(fx.view.is_empty() && !fx.authority.is_empty());
}

#[test]
fn authority_effects_round_trip_through_json() {
    for e in [
        AuthorityEffect::Spawn {
            group: 1,
            tab: 2,
            pane: 3,
        },
        AuthorityEffect::Release {
            pane: 1,
            session: Some("s".into()),
            mode: ReleaseMode::Detach,
        },
        AuthorityEffect::Release {
            pane: 1,
            session: None,
            mode: ReleaseMode::Kill,
        },
        AuthorityEffect::ReleaseDrawer {
            group: 2,
            session: "drawer-s".into(),
            mode: ReleaseMode::Detach,
        },
        AuthorityEffect::PersistLayout {
            when: PersistWhen::Debounced,
        },
        AuthorityEffect::PersistActive,
    ] {
        let json = serde_json::to_string(&e).unwrap();
        assert_eq!(
            serde_json::from_str::<AuthorityEffect>(&json).unwrap(),
            e,
            "{json}"
        );
    }
    for e in [
        ViewEffect::LayoutChanged { tab: 1 },
        ViewEffect::TabsChanged { group: 1 },
        ViewEffect::GroupsChanged,
        ViewEffect::FocusChanged {
            focus: Some(Focus {
                group: 1,
                tab: 2,
                pane: 3,
            }),
        },
        ViewEffect::FocusChanged { focus: None },
        ViewEffect::TabFocusChanged { tab: 1, pane: 2 },
    ] {
        let json = serde_json::to_string(&e).unwrap();
        assert_eq!(
            serde_json::from_str::<ViewEffect>(&json).unwrap(),
            e,
            "{json}"
        );
    }
}
