//! Conversion to and from the host's persisted columns, repair of trees the
//! host already wrote, and adoption.

use std::collections::BTreeSet;

use crate::center::{Branch, CenterTree, Dir};
use crate::geom::Rect;

use super::*;

const HOST_PANE_TREE: &str = r#"{"Split":{"dir":"Row","children":[{"weight":1.0,"child":{"Leaf":3}},{"weight":1.0,"child":{"Leaf":7}}]}}"#;

fn host_row() -> PersistedTab {
    PersistedTab {
        title: "build".into(),
        pane_tree: HOST_PANE_TREE.into(),
        focused_pane: 7,
        pane_cwds: r#"{"3":"/wt/a","7":"/wt/b","99":"/stale"}"#.into(),
        pane_cmds: r#"{"7":{"argv":["nvim","src/main.rs"],"cwd":"/wt/b"}}"#.into(),
        pane_sessions: r#"{"3":{"provider":"sprites","id":"sb1","session":"s9"},"7":{"provider":"daemon","id":"local","session":"d7"}}"#.into(),
        scrollback_snapshot: r#"{"3":"$ cargo test\n"}"#.into(),
        ..PersistedTab::default()
    }
}

fn blank(tree: &str) -> PersistedTab {
    PersistedTab {
        pane_tree: tree.into(),
        ..PersistedTab::default()
    }
}

#[test]
fn the_host_pane_tree_json_is_the_models_tree() {
    let tree = row(vec![leaf(3), leaf(7)]);
    assert_eq!(serde_json::to_string(&tree).expect("ser"), HOST_PANE_TREE);
    let r = Tab::from_persisted(5, 0, &host_row());
    let t = &r.tab;
    assert!(!r.repaired);
    assert_eq!(
        (t.tree.clone(), t.id, t.title.as_str(), t.focused),
        (tree, 5, "build", 7)
    );
    assert_eq!(
        r.captures[&7].program,
        Some(PaneCmd {
            argv: vec!["nvim".into(), "src/main.rs".into()],
            cwd: Some("/wt/b".into())
        })
    );
    assert_eq!(r.captures[&3].cwd.as_deref(), Some("/wt/a"));
    assert_eq!(r.captures[&3].scrollback.as_deref(), Some("$ cargo test\n"));
    assert!(
        !r.captures.contains_key(&99),
        "stale map entries are pruned"
    );
    // A non-daemon provider stays a provider session.
    assert_eq!(
        t.panes[&3].provider.as_ref().map(|p| p.session.as_str()),
        Some("s9")
    );
    assert_eq!(t.panes[&3].session, None);
}

#[test]
fn d10_the_daemon_session_has_one_source_of_truth() {
    // `snapshot.rs:82-95` persists a daemon pane's `provider_session()` as
    // `{provider:"daemon", id, session}`; `panes.rs:1246-1262` reattaches from
    // `pane_sessions` entries with `provider == "daemon"`; `session.rs:575-580`
    // kills orphans by them. The model reads them into `slot.session`.
    let r = Tab::from_persisted(0, 0, &host_row());
    let slot = &r.tab.panes[&7];
    assert_eq!(slot.session.as_deref(), Some("d7"));
    assert_eq!(slot.sandbox.as_deref(), Some("local"));
    assert_eq!(slot.provider, None, "not duplicated as a provider session");
    // And back, byte for byte the entry the host wrote.
    let back = r.tab.to_persisted(&r.captures);
    let sessions: serde_json::Value = serde_json::from_str(&back.pane_sessions).unwrap();
    assert_eq!(
        sessions["7"],
        serde_json::json!({"provider":"daemon","id":"local","session":"d7"})
    );
    assert_eq!(sessions["3"]["provider"], "sprites");
    // So a restored pane reattaches rather than respawning: it is materialized
    // (the plan names it) with its session already known.
    let mut m = SessionModel::new();
    let op = m
        .adopt_group_op(Group::new(0, "g", GroupKind::Branch, "/g", r.tab), true)
        .unwrap();
    let fx = ok(&mut m, op);
    assert_eq!(
        fx.spawned().len(),
        2,
        "materialize = attach where a session is known"
    );
    assert!(m.sessions().any(|s| s == "d7"));
    // One daemon session, one pane: a persisted duplicate loses the second.
    let dup = PersistedTab {
        pane_tree: HOST_PANE_TREE.into(),
        pane_sessions: r#"{"3":{"provider":"daemon","id":"a","session":"same"},"7":{"provider":"daemon","id":"b","session":"same"}}"#.into(),
        ..PersistedTab::default()
    };
    let r = Tab::from_persisted(0, 0, &dup);
    assert_eq!(r.tab.panes[&3].session.as_deref(), Some("same"));
    assert_eq!(r.tab.panes[&7].session, None);
}

#[test]
fn persisted_tabs_round_trip_and_match_the_hosts_encoding() {
    let r = Tab::from_persisted(0, 0, &host_row());
    let back = r.tab.to_persisted(&r.captures);
    assert_eq!(back.pane_tree, HOST_PANE_TREE);
    assert_eq!((back.focused_pane, back.title.as_str()), (7, "build"));
    // The stale pane 99 is pruned; everything else survives.
    assert_eq!(back.pane_cwds, r#"{"3":"/wt/a","7":"/wt/b"}"#);
    let again = Tab::from_persisted(0, 0, &back);
    assert_eq!(
        (again.tab.clone(), again.captures.clone()),
        (r.tab.clone(), r.captures.clone())
    );

    // Empty maps persist as empty strings, as in the host.
    let plain = Tab::single(1, "1", 0, slot()).to_persisted(&Captures::new());
    for col in [
        &plain.pane_cwds,
        &plain.pane_cmds,
        &plain.pane_sessions,
        &plain.scrollback_snapshot,
        &plain.pane_tools,
        &plain.pane_titles,
    ] {
        assert_eq!(col, "");
    }
}

#[test]
fn tool_and_pane_names_persist_in_the_additive_columns() {
    let mut tab = Tab::single(
        0,
        "lazygit",
        0,
        PaneSlot {
            tool: Some("lazygit".into()),
            title: Some("git".into()),
            ..slot()
        },
    );
    tab.title = "lazygit".into();
    let p = tab.to_persisted(&Captures::new());
    assert_eq!(p.pane_tools, r#"{"0":"lazygit"}"#);
    assert_eq!(p.pane_titles, r#"{"0":"git"}"#);
    let r = Tab::from_persisted(0, 0, &p);
    assert_eq!(r.tab.panes[&0].tool.as_deref(), Some("lazygit"));
    assert_eq!(r.tab.panes[&0].title.as_deref(), Some("git"));
}

#[test]
fn malformed_persisted_tabs_degrade_like_the_host() {
    // Not JSON: a single pane 0 (session.rs:122-125); an empty title becomes
    // ordinal + 1.
    let r = Tab::from_persisted(0, 2, &blank("this is not json"));
    assert_eq!(
        (
            r.tab.tree.clone(),
            r.tab.title.as_str(),
            r.tab.focused,
            r.repaired
        ),
        (leaf(0), "3", 0, true)
    );
    assert_eq!(Tab::from_persisted(0, 0, &blank("")).tab.tree, leaf(0));
    // Nothing survives: a single pane.
    for json in [
        r#"{"Split":{"dir":"Row","children":[]}}"#,
        r#"{"Leaf":4294967295}"#,
        r#"{"Stack":{"panes":[],"active":0}}"#,
    ] {
        assert_eq!(
            Tab::from_persisted(0, 0, &blank(json)).tab.tree,
            leaf(0),
            "{json}"
        );
    }
    // Malformed maps give no hints; a negative or non-leaf focus is repaired.
    let r = Tab::from_persisted(
        0,
        0,
        &PersistedTab {
            pane_tree: HOST_PANE_TREE.into(),
            focused_pane: -4,
            pane_cwds: "{{{".into(),
            ..PersistedTab::default()
        },
    );
    assert_eq!(r.tab.focused, 3);
    assert!(r.captures.is_empty());
    let r = Tab::from_persisted(
        0,
        0,
        &PersistedTab {
            pane_tree: HOST_PANE_TREE.into(),
            focused_pane: 50,
            ..PersistedTab::default()
        },
    );
    assert_eq!(r.tab.focused, 3);
}

#[test]
fn d15_stale_focus_resolves_to_the_leftmost_visible_pane() {
    // `sidebar_activate.rs:228-236` `repair_stale_focus`: the visible pane with
    // the smallest x — not the first leaf in tree order. They differ when the
    // tree starts with a stack whose expanded member is not its first.
    let tree = row(vec![stack(&[1, 2], 1), leaf(3)]);
    let json = serde_json::to_string(&tree).unwrap();
    let r = Tab::from_persisted(
        0,
        0,
        &PersistedTab {
            pane_tree: json,
            focused_pane: 77,
            ..PersistedTab::default()
        },
    );
    assert_eq!(r.tab.focused, 2, "host: pane 2 is the visible one at x = 0");
    assert_eq!(
        r.tab.first_pane(),
        Some(1),
        "first leaf in tree order would be 1"
    );
    assert_eq!(leftmost_visible(&tree, Rect::full(100, 40)), Some(2));
    assert_eq!(leftmost_visible(&leaf(9), Rect::full(0, 0)), Some(9));
}

fn tree_with(children: Vec<(f32, CenterTree)>) -> CenterTree {
    CenterTree::Split {
        dir: Dir::Row,
        children: children
            .into_iter()
            .map(|(weight, child)| Branch { weight, child })
            .collect(),
    }
}

#[test]
fn repair_keeps_everything_that_can_be_kept() {
    // (input, repaired) — what real databases may already contain.
    let cases: Vec<(&str, CenterTree, Option<CenterTree>)> = vec![
        // The old `remove` bug: an empty stack beside a pane.
        (
            "empty stack",
            tree_with(vec![(1.0, leaf(4)), (1.0, stack(&[], 0))]),
            Some(leaf(4)),
        ),
        // ...and a split of only holes.
        (
            "all holes",
            tree_with(vec![(1.0, stack(&[], 0)), (1.0, tree_with(vec![]))]),
            None,
        ),
        // A repeated leaf: the first occurrence wins.
        (
            "duplicate leaf",
            tree_with(vec![(1.0, leaf(1)), (2.0, leaf(1)), (1.0, leaf(2))]),
            Some(tree_with(vec![(1.0, leaf(1)), (1.0, leaf(2))])),
        ),
        // A stack active out of range.
        (
            "stack active",
            tree_with(vec![(1.0, stack(&[1, 2], 9)), (1.0, leaf(3))]),
            Some(tree_with(vec![(1.0, stack(&[1, 2], 1)), (1.0, leaf(3))])),
        ),
        // Dropped members before the active one keep the same pane expanded.
        (
            "stack dup before active",
            stack(&[1, 1, 2], 2),
            Some(stack(&[1, 2], 1)),
        ),
        // Bad weights become 1.0.
        (
            "weights",
            tree_with(vec![
                (f32::NAN, leaf(1)),
                (-3.0, leaf(2)),
                (f32::MAX, leaf(3)),
                (0.5, leaf(4)),
            ]),
            Some(tree_with(vec![
                (1.0, leaf(1)),
                (1.0, leaf(2)),
                (1.0, leaf(3)),
                (0.5, leaf(4)),
            ])),
        ),
        // A one-child split collapses to its child; a one-member stack stays.
        ("one child", tree_with(vec![(1.0, leaf(1))]), Some(leaf(1))),
        (
            "one member stack",
            tree_with(vec![(1.0, leaf(1)), (1.0, stack(&[2], 0))]),
            Some(tree_with(vec![(1.0, leaf(1)), (1.0, stack(&[2], 0))])),
        ),
        // The reserved range cannot be a real pane.
        (
            "reserved leaf",
            tree_with(vec![(1.0, leaf(u32::MAX)), (1.0, leaf(5))]),
            Some(leaf(5)),
        ),
        // A sound tree is untouched.
        (
            "sound",
            tree_with(vec![(1.0, leaf(1)), (3.0, stack(&[2, 3], 1))]),
            Some(tree_with(vec![(1.0, leaf(1)), (3.0, stack(&[2, 3], 1))])),
        ),
    ];
    for (name, input, want) in cases {
        let got = repair_tree(&input);
        assert_eq!(got, want, "{name}");
        if let Some(t) = got {
            assert_eq!(TreeFault::of(&t), None, "{name}: repaired trees are sound");
        }
    }
}

#[test]
fn repair_is_safe_on_a_tree_deeper_than_the_limit() {
    let mut t = leaf(0);
    for i in 1..=(MAX_TREE_DEPTH as u32 * 4) {
        t = row(vec![t, leaf(i)]);
    }
    let fixed = repair_tree(&t).expect("the shallow part survives");
    assert_eq!(TreeFault::of(&fixed), None);
}

#[test]
fn a_persisted_empty_stack_tree_loads_repairs_and_keeps_its_sessions() {
    // The review's scenario (D11): `Row[Leaf 4, Stack[]]` with a daemon
    // session for pane 4. The host restores pane 4 beside a hole; the model
    // must not drop the tab to one fresh shell and lose the session.
    let tree = tree_with(vec![(1.0, leaf(4)), (1.0, stack(&[], 0))]);
    let row_ = PersistedTab {
        title: "t".into(),
        pane_tree: serde_json::to_string(&tree).unwrap(),
        focused_pane: 4,
        pane_sessions: r#"{"4":{"provider":"daemon","id":"x","session":"keep-me"}}"#.into(),
        ..PersistedTab::default()
    };
    let r = Tab::from_persisted(0, 0, &row_);
    assert!(r.repaired);
    assert_eq!(r.tab.tree, leaf(4));
    assert_eq!(r.tab.panes[&4].session.as_deref(), Some("keep-me"));
    // The repaired form is what gets persisted from now on.
    let back = r.tab.to_persisted(&r.captures);
    assert_eq!(back.pane_tree, r#"{"Leaf":4}"#);
    assert!(!Tab::from_persisted(0, 0, &back).repaired);
}

#[test]
fn adopt_group_op_moves_a_resurrected_group_onto_fresh_ids() {
    // D16: `WorktreeGroup::new` / `Tab::new` seed `Leaf(0)` in every new group
    // (`session.rs:111-122`, `257-266`), so two groups sharing pane 0 are
    // normal in the host. Both adopt onto distinct ids.
    let mut m = two_groups();
    let mut g = Group::new(
        77,
        "app/resurrected",
        GroupKind::Branch,
        "/r",
        Tab::from_persisted(88, 0, &host_row()).tab,
    );
    g.tabs.push(Tab::from_persisted(89, 1, &host_row()).tab);
    g.active_tab = 1;
    // Both tabs carry daemon session d7: the second loses it.
    let rev = m.rev;
    let op = m.adopt_group_op(g, false).expect("adopt");
    let fx = ok(&mut m, op);
    assert_eq!(m.rev, rev + 1, "adoption is an op: one delta");
    assert_eq!(
        m.active_group, 1,
        "a warm adoption never moves the active pointers"
    );
    let adopted = m.group(2).expect("group");
    assert_eq!(adopted.active_tab, 1);
    let panes: BTreeSet<PaneId> = adopted
        .tabs
        .iter()
        .flat_map(|t| t.panes.keys().copied())
        .collect();
    assert_eq!(panes.len(), 4, "every pane got a distinct fresh id");
    assert!(panes.iter().all(|p| *p >= 2));
    let sessions: Vec<&String> = adopted
        .tabs
        .iter()
        .flat_map(|t| t.panes.values())
        .filter_map(|s| s.session.as_ref())
        .collect();
    assert_eq!(sessions, vec!["d7"]);
    // Not shown, but a neighbour of the shown group: only its remembered tab
    // is prewarmed (`panes.rs:1558-1575`).
    let remembered: BTreeSet<PaneId> = adopted.tabs[1].panes.keys().copied().collect();
    assert_eq!(
        fx.spawned().into_iter().collect::<BTreeSet<_>>(),
        remembered
    );
    // The tab's focus and tree came across the remap.
    let t = &adopted.tabs[0];
    assert_eq!(t.focused, *t.panes.keys().nth(1).unwrap());
    // Two groups that both come off the shared placeholder `Leaf(0)`.
    for name in ["x1", "x2"] {
        let op = m
            .adopt_group_op(
                Group::new(
                    0,
                    name,
                    GroupKind::Branch,
                    "",
                    Tab::single(0, "1", 0, slot()),
                ),
                false,
            )
            .unwrap();
        ok(&mut m, op);
    }
    // Errors: a taken name; an unsound tree (repair first).
    assert_eq!(
        m.adopt_group_op(
            Group::new(
                0,
                "app/resurrected",
                GroupKind::Branch,
                "",
                Tab::single(0, "1", 0, slot())
            ),
            false
        ),
        Err(OpError::DuplicateGroupName("app/resurrected".into()))
    );
    let mut bad = Group::new(
        0,
        "bad",
        GroupKind::Branch,
        "",
        Tab::single(0, "1", 0, slot()),
    );
    bad.tabs[0].tree = row(vec![leaf(0), leaf(0)]);
    assert!(matches!(
        m.adopt_group_op(bad, false),
        Err(OpError::Malformed(Violation::MalformedTree {
            fault: TreeFault::DuplicateLeaf(0),
            ..
        }))
    ));
    assert_eq!(m.validate(), Ok(()));
}

#[test]
fn adopt_group_op_drops_drawer_sessions_already_owned_by_model_or_group() {
    let mut m = SessionModel::new();
    let mut owner = Group::new(
        0,
        "drawer-owner",
        GroupKind::Branch,
        "/owner",
        Tab::single(0, "1", 0, live("center-session")),
    );
    owner.drawer.session = Some("drawer-session".into());
    ok(
        &mut m,
        SessionOp::AddGroup {
            group: owner,
            activate: false,
        },
    );

    let mut adopted = Group::new(
        90,
        "adopted-drawer",
        GroupKind::Branch,
        "/adopted",
        Tab::single(90, "1", 90, live("new-session")),
    );
    adopted.drawer.session = Some("center-session".into());
    let op = m.adopt_group_op(adopted, false).unwrap();
    let SessionOp::AddGroup { group, .. } = op else {
        panic!("adoption is AddGroup")
    };
    assert_eq!(
        group.drawer.session, None,
        "collision with live center is dropped"
    );
    ok(
        &mut m,
        SessionOp::AddGroup {
            group,
            activate: false,
        },
    );

    let mut drawer_collision = Group::new(
        91,
        "adopted-drawer-collision",
        GroupKind::Branch,
        "/adopted-drawer-collision",
        Tab::single(91, "1", 91, live("another-session")),
    );
    drawer_collision.drawer.session = Some("drawer-session".into());
    let op = m.adopt_group_op(drawer_collision, false).unwrap();
    let SessionOp::AddGroup { group, .. } = op else {
        panic!("adoption is AddGroup")
    };
    assert_eq!(
        group.drawer.session, None,
        "collision with live drawer is dropped"
    );
    ok(
        &mut m,
        SessionOp::AddGroup {
            group,
            activate: false,
        },
    );

    let mut duplicate_inside = Group::new(
        92,
        "duplicate-drawer",
        GroupKind::Branch,
        "/duplicate",
        Tab::single(92, "1", 92, live("shared-incoming")),
    );
    duplicate_inside.drawer.session = Some("shared-incoming".into());
    let op = m.adopt_group_op(duplicate_inside, false).unwrap();
    let SessionOp::AddGroup { group, .. } = op else {
        panic!("adoption is AddGroup")
    };
    assert_eq!(
        group.drawer.session, None,
        "incoming center owns the duplicate first"
    );
    ok(
        &mut m,
        SessionOp::AddGroup {
            group,
            activate: false,
        },
    );
    assert_eq!(m.validate(), Ok(()));
}

#[test]
fn captures_are_not_model_state() {
    // P6: scrollback in the replicated model made a stripped delta fail to
    // reproduce the authority's revision, looping followers on snapshot
    // refetch at every persist. Now there is no op that carries it at all.
    let json = serde_json::to_string(&SessionModel::new()).unwrap();
    assert!(!json.contains("scrollback") && !json.contains("cwd"));
    let slot_json = serde_json::to_string(&PaneSlot::default()).unwrap();
    assert_eq!(slot_json, "{}");
    // The authority prunes captures of panes that left.
    let mut m = two_groups();
    let mut captures = Captures::new();
    captures.insert(
        0,
        PaneCapture {
            cwd: Some("/a".into()),
            ..PaneCapture::default()
        },
    );
    captures.insert(
        1,
        PaneCapture {
            scrollback: Some("x".into()),
            ..PaneCapture::default()
        },
    );
    captures.insert(
        42,
        PaneCapture {
            cwd: Some("/gone".into()),
            ..PaneCapture::default()
        },
    );
    ok(
        &mut m,
        SessionOp::CloseGroup {
            group: 0,
            mode: ReleaseMode::Kill,
        },
    );
    m.prune_captures(&mut captures);
    assert_eq!(captures.keys().copied().collect::<Vec<_>>(), vec![1]);
    assert!(PaneCapture::default().is_empty());
}
