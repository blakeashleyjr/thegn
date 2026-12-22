//! `validate`, `TreeFault`, lookups and the id-space bounds.

use std::collections::BTreeMap;

use crate::center::{Branch, CenterTree, Dir};

use super::*;

#[test]
fn empty_and_default_models_are_valid() {
    assert_eq!(SessionModel::new().validate(), Ok(()));
    assert_eq!(SessionModel::default().schema, SCHEMA);
    assert_eq!(Tab::default().panes.len(), 1);
    assert_eq!(Group::default().tabs.len(), 1);
}

fn violations(m: &SessionModel) -> Vec<Violation> {
    m.validate().expect_err("model should be invalid")
}

/// Two groups plus a second tab in group 0; per-workspace memory cleared so a
/// test can retarget ids without also tripping the stale-memory check.
fn base() -> SessionModel {
    let mut m = two_groups();
    add_tab(&mut m, 0);
    m.workspace_active.clear();
    m
}

#[test]
fn validate_reports_every_invariant() {
    assert_eq!(base().validate(), Ok(()));

    let mut m = base();
    m.schema = SCHEMA + 1;
    assert_eq!(
        violations(&m),
        vec![Violation::UnsupportedSchema(SCHEMA + 1)]
    );

    let mut m = base();
    m.active_group = 9;
    assert_eq!(
        violations(&m),
        vec![Violation::ActiveGroupOutOfRange { active: 9, len: 2 }]
    );
    let mut empty = SessionModel::new();
    empty.active_group = 1;
    assert_eq!(
        violations(&empty),
        vec![Violation::ActiveGroupOutOfRange { active: 1, len: 0 }]
    );

    let mut m = base();
    m.groups[1].name = "app/home".into();
    assert_eq!(
        violations(&m),
        vec![Violation::DuplicateGroupName("app/home".into())]
    );

    let mut m = base();
    m.groups[1].tabs.clear();
    assert_eq!(violations(&m), vec![Violation::EmptyGroup(1)]);

    let mut m = base();
    m.groups[0].active_tab = 5;
    assert_eq!(
        violations(&m),
        vec![Violation::ActiveTabOutOfRange {
            group: 0,
            active: 5,
            len: 2
        }]
    );

    let mut m = base();
    m.groups[1].id = 0;
    assert_eq!(
        violations(&m),
        vec![Violation::DuplicateId {
            kind: IdKind::Group,
            id: 0
        }]
    );

    let mut m = base();
    m.groups[1].tabs[0].id = 0;
    assert_eq!(
        violations(&m),
        vec![Violation::DuplicateId {
            kind: IdKind::Tab,
            id: 0
        }]
    );

    let mut m = base();
    m.groups[1].tabs[0].tree = leaf(0);
    m.groups[1].tabs[0].panes = BTreeMap::from([(0, slot())]);
    m.groups[1].tabs[0].focused = 0;
    assert_eq!(
        violations(&m),
        vec![Violation::DuplicateId {
            kind: IdKind::Pane,
            id: 0
        }]
    );

    let mut m = base();
    m.groups[0].tabs[0].tree = row(vec![leaf(0), leaf(0)]);
    assert_eq!(
        violations(&m),
        vec![Violation::MalformedTree {
            tab: 0,
            fault: TreeFault::DuplicateLeaf(0)
        }]
    );

    let mut m = base();
    m.groups[0].tabs[0].panes.insert(77, slot());
    assert_eq!(
        violations(&m),
        vec![Violation::SlotWithoutLeaf { tab: 0, pane: 77 }]
    );

    let mut m = base();
    m.groups[0].tabs[0].panes.clear();
    assert_eq!(
        violations(&m),
        vec![Violation::LeafWithoutSlot { tab: 0, pane: 0 }]
    );

    let mut m = base();
    m.groups[0].tabs[0].focused = 99;
    assert_eq!(
        violations(&m),
        vec![Violation::FocusNotLive { tab: 0, pane: 99 }]
    );

    let mut m = base();
    m.next_group = 0;
    m.next_tab = 0;
    m.next_pane = 0;
    let v = violations(&m);
    for (kind, used) in [(IdKind::Group, 1), (IdKind::Tab, 2), (IdKind::Pane, 2)] {
        assert!(v.contains(&Violation::CounterBehind {
            kind,
            next: 0,
            used
        }));
    }
}

#[test]
fn validate_rejects_the_states_the_review_found_it_accepted() {
    // A one-child split (P8).
    let mut m = base();
    m.groups[0].tabs[0].tree = CenterTree::Split {
        dir: Dir::Row,
        children: vec![Branch {
            weight: 1.0,
            child: leaf(0),
        }],
    };
    assert_eq!(
        violations(&m),
        vec![Violation::MalformedTree {
            tab: 0,
            fault: TreeFault::SingleChildSplit
        }]
    );

    // Empty names and titles.
    let mut m = base();
    m.groups[1].name.clear();
    m.groups[0].tabs[0].title.clear();
    let v = violations(&m);
    assert!(v.contains(&Violation::EmptyGroupName(1)));
    assert!(v.contains(&Violation::EmptyTabTitle(0)));

    // Two panes on one daemon session: closing one would kill the other.
    let mut m = base();
    m.groups[1].tabs[0].panes.get_mut(&1).unwrap().session = Some("s0".into());
    assert_eq!(
        violations(&m),
        vec![Violation::DuplicateSession("s0".into())]
    );

    // Huge finite weights sum to infinity (P8).
    let mut m = base();
    m.groups[0].tabs[0].tree = row(vec![leaf(0), leaf(900)]);
    m.groups[0].tabs[0].panes.insert(900, slot());
    m.next_pane = 901;
    assert_eq!(m.validate(), Ok(()));
    if let CenterTree::Split { children, .. } = &mut m.groups[0].tabs[0].tree {
        children[0].weight = f32::MAX;
    }
    assert_eq!(
        violations(&m),
        vec![Violation::MalformedTree {
            tab: 0,
            fault: TreeFault::BadWeight
        }]
    );

    // A counter at the top of the id space cannot mint again (P1).
    let mut m = base();
    m.next_pane = u32::MAX;
    assert!(violations(&m).contains(&Violation::CounterOverflow {
        kind: IdKind::Pane,
        next: u32::MAX
    }));

    // Reserved and placeholder ids; a prediction may hold placeholders.
    let mut m = SessionModel::new();
    m.groups.push(Group {
        id: u32::MAX,
        name: "g".into(),
        tabs: vec![Tab::single(
            LOCAL_ID_BASE + 3,
            "1",
            LOCAL_ID_BASE + 4,
            slot(),
        )],
        ..Group::default()
    });
    m.next_group = 1;
    m.next_tab = 1;
    m.next_pane = 1;
    let v = violations(&m);
    assert!(v.contains(&Violation::ReservedId {
        kind: IdKind::Group,
        id: u32::MAX
    }));
    assert!(v.contains(&Violation::ReservedId {
        kind: IdKind::Tab,
        id: LOCAL_ID_BASE + 3
    }));
    m.groups[0].id = 0;
    assert_eq!(m.validate_predicted(), Ok(()));
    assert!(m.validate().is_err());

    // Per-workspace memory must name a group of that workspace.
    let mut m = two_groups();
    m.workspace_active.insert("elsewhere".into(), 0);
    assert_eq!(
        violations(&m),
        vec![Violation::StaleWorkspaceActive("elsewhere".into())]
    );

    // Limits.
    let mut m = base();
    m.groups[0].name = "x".repeat(MAX_TEXT_LEN + 1);
    assert_eq!(violations(&m), vec![Violation::TextTooLong]);
    let mut m = base();
    let tab = m.groups[0].tabs[0].clone();
    for i in 0..MAX_TABS_PER_GROUP {
        let mut t = tab.clone();
        t.id = 10_000 + i as u32;
        t.panes = BTreeMap::from([(20_000 + i as u32, slot())]);
        t.tree = leaf(20_000 + i as u32);
        t.focused = 20_000 + i as u32;
        m.groups[0].tabs.push(t);
    }
    m.next_tab = 30_000;
    m.next_pane = 30_000;
    assert!(violations(&m).contains(&Violation::TooManyTabs(0)));
    let mut m = base();
    let ids: Vec<u32> = (100..100 + MAX_PANES_PER_TAB as u32 + 1).collect();
    m.groups[0].tabs[0].tree = stack(&ids, 0);
    m.groups[0].tabs[0].panes = ids.iter().map(|p| (*p, slot())).collect();
    m.groups[0].tabs[0].focused = 100;
    m.next_pane = 500;
    assert!(violations(&m).contains(&Violation::TooManyPanes(0)));
}

#[test]
fn tree_faults_are_found_at_depth() {
    use TreeFault::*;
    assert_eq!(TreeFault::of(&leaf(1)), None);
    assert_eq!(TreeFault::of(&row(vec![leaf(1), leaf(2)])), None);
    assert_eq!(
        TreeFault::of(&row(vec![leaf(1), leaf(1)])),
        Some(DuplicateLeaf(1))
    );
    assert_eq!(
        TreeFault::of(&CenterTree::Split {
            dir: Dir::Col,
            children: vec![]
        }),
        Some(EmptySplit)
    );
    assert_eq!(TreeFault::of(&stack(&[], 0)), Some(EmptyStack));
    assert_eq!(
        TreeFault::of(&stack(&[1, 2], 2)),
        Some(StackActiveOutOfRange)
    );
    assert_eq!(TreeFault::of(&stack(&[1, 1], 0)), Some(DuplicateLeaf(1)));
    assert_eq!(
        TreeFault::of(&row(vec![leaf(1), stack(&[2, 1], 0)])),
        Some(DuplicateLeaf(1))
    );
    for bad in [f32::NAN, f32::INFINITY, -1.0, MAX_WEIGHT * 2.0] {
        let t = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: bad,
                    child: leaf(1),
                },
                Branch {
                    weight: 1.0,
                    child: leaf(2),
                },
            ],
        };
        assert_eq!(TreeFault::of(&t), Some(BadWeight), "{bad}");
    }
}

#[test]
fn recursion_is_bounded_before_anything_recurses() {
    // Far deeper than any stack could take if a walk recursed unchecked.
    let mut t = leaf(0);
    for i in 1..200_000u32 {
        t = CenterTree::Split {
            dir: Dir::Row,
            children: vec![
                Branch {
                    weight: 1.0,
                    child: t,
                },
                Branch {
                    weight: 1.0,
                    child: leaf(i),
                },
            ],
        };
        if i == MAX_TREE_DEPTH as u32 + 2 {
            break;
        }
    }
    assert_eq!(TreeFault::of(&t), Some(TreeFault::TooDeep));
    // Exactly at the limit is fine.
    let mut ok_tree = leaf(0);
    for i in 1..=MAX_TREE_DEPTH as u32 {
        ok_tree = row(vec![ok_tree, leaf(i)]);
    }
    assert_eq!(TreeFault::of(&ok_tree), None);
}

#[test]
fn lookups_resolve_by_stable_id() {
    let m = two_groups();
    assert_eq!(m.group(1).map(|g| g.name.as_str()), Some("app/feat"));
    assert!(m.group(9).is_none());
    assert_eq!(m.tab(1).map(|(g, t)| (g.id, t.id)), Some((1, 1)));
    assert!(m.tab(9).is_none());
    assert_eq!(m.pane(0).map(|(g, t)| (g.id, t.id)), Some((0, 0)));
    assert!(m.pane(9).is_none());
    assert_eq!(m.active().map(|g| g.id), Some(1));
    assert_eq!(m.active_tab().map(|t| t.id), Some(1));
    assert_eq!(
        m.focus(),
        Some(Focus {
            group: 1,
            tab: 1,
            pane: 1
        })
    );
    assert_eq!(SessionModel::new().focus(), None);
    assert_eq!(m.groups[0].active().map(|t| t.id), Some(0));
    assert_eq!(m.groups[0].tabs[0].first_pane(), Some(0));
}

#[test]
fn group_for_workspace_returns_where_you_left_it() {
    // The host keeps one `Session` per workspace, each with its own active
    // group (session.rs persist_active_tab / `Session::active`); switching back
    // to a workspace lands on the group last active there.
    let mut m = SessionModel::new();
    for (name, ws) in [("a/1", "A"), ("a/2", "A"), ("b/1", "B")] {
        let (g, t, p) = (m.next_group_id(), m.next_tab_id(), m.next_pane_id());
        let mut group = Group::new(
            g,
            name,
            GroupKind::Branch,
            "/p",
            Tab::single(t, "1", p, slot()),
        );
        group.workspace = ws.into();
        ok(
            &mut m,
            SessionOp::AddGroup {
                group,
                activate: true,
            },
        );
    }
    // Active is b/1 (B). Go to a/2, then to B, then ask for A again.
    ok(&mut m, SessionOp::ActivateGroup { group: 1 });
    ok(&mut m, SessionOp::ActivateGroup { group: 2 });
    assert_eq!(m.group_for_workspace("A").map(|g| g.id), Some(1));
    assert_eq!(m.group_for_workspace("B").map(|g| g.id), Some(2));
    // Close the remembered group: fall back to the workspace's first.
    ok(
        &mut m,
        SessionOp::CloseGroup {
            group: 1,
            mode: ReleaseMode::Kill,
        },
    );
    assert_eq!(m.group_for_workspace("A").map(|g| g.id), Some(0));
    assert!(m.group_for_workspace("nope").is_none());
}

#[test]
fn group_kind_strings_match_the_host() {
    for (k, s) in [
        (GroupKind::Home, "home"),
        (GroupKind::Branch, "branch"),
        (GroupKind::Terminal, "terminal"),
    ] {
        assert_eq!(k.as_str(), s);
        assert_eq!(GroupKind::parse(s), k);
    }
    assert_eq!(GroupKind::parse("anything else"), GroupKind::Branch);
    let t = Group::terminal(3, "ssh", 4, 5, slot());
    assert_eq!(
        (t.kind, t.path.as_str(), t.tabs[0].title.as_str()),
        (GroupKind::Terminal, "", "main")
    );
}

#[test]
fn the_model_round_trips_and_tolerates_missing_and_unknown_fields() {
    let mut m = two_groups();
    add_tab(&mut m, 0);
    let json = serde_json::to_string(&m).unwrap();
    assert_eq!(serde_json::from_str::<SessionModel>(&json).unwrap(), m);
    // Every field has a default: an empty object is a valid empty model.
    let empty: SessionModel = serde_json::from_str("{}").unwrap();
    assert_eq!(empty.validate(), Ok(()));
    // A schema-1 snapshot carried `grow`, `cwd`, `program` and `scrollback`;
    // they are ignored rather than rejected.
    let old = r#"{"groups":[{"id":0,"name":"g","tabs":[{"id":0,"title":"1","tree":{"Leaf":0},
        "focused":0,"grow":"Maximized","panes":[{"pane":0,"slot":{"cwd":"/w","scrollback":"x"}}]}]}],
        "next_group":1,"next_tab":1,"next_pane":1}"#;
    let m: SessionModel = serde_json::from_str(old).unwrap();
    assert_eq!(m.validate(), Ok(()));
    assert_eq!(m.groups[0].tabs[0].panes[&0], slot());
}
