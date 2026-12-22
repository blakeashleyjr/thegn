//! Deltas, requests, acknowledgements, serde forms and the optimistic replica.

use crate::center::{Dir, Move, Side};

use super::net::{Msg, Net};
use super::*;

fn origin(client: ClientId, seq: u64) -> OpOrigin {
    OpOrigin { client, seq }
}

// ---------------------------------------------------------------- deltas

#[test]
fn a_follower_fed_the_deltas_converges() {
    let mut auth = SessionModel::new();
    let mut follower = SessionModel::new();
    let mut ops = vec![SessionOp::AddGroup {
        group: Group::new(
            0,
            "g",
            GroupKind::Branch,
            "/g",
            Tab::single(0, "1", 0, live("s0")),
        ),
        activate: true,
    }];
    ops.push(SessionOp::SplitPane {
        pane: 0,
        dir: Dir::Row,
        new: 1,
        slot: slot(),
    });
    ops.push(SessionOp::SwapPanes { a: 0, b: 1 });
    ops.push(SessionOp::SetPaneSession {
        pane: 1,
        session: "s1".into(),
    });
    for op in ops {
        let (fx, delta) = auth.apply_with_delta(&op).unwrap();
        assert!(!fx.is_empty());
        let delta = delta.expect("a changing op has a delta");
        assert_eq!(
            (delta.base_rev + 1, delta.origin, delta.ids.is_empty()),
            (delta.rev, None, true)
        );
        // A follower is handed view effects only: spawning and persisting are
        // the authority's, and the type has no way to say otherwise.
        let view: Vec<ViewEffect> = follower.apply_delta(&delta).unwrap();
        assert_eq!(view, fx.view);
        assert_eq!(follower, auth);
    }
    // An op that changes nothing has no delta.
    let (fx, delta) = auth
        .apply_with_delta(&SessionOp::FocusPane { pane: 1 })
        .unwrap();
    assert!(fx.is_empty() && delta.is_none());
    // An error has neither.
    assert!(
        auth.apply_with_delta(&SessionOp::FocusPane { pane: 99 })
            .is_err()
    );
}

#[test]
fn a_layout_delta_requests_a_view_relayout() {
    let mut auth = two_groups();
    let mut follower = auth.clone();
    let new = auth.next_pane_id();
    let focused = auth.active_tab().unwrap().focused;
    let op = layout(1, row(vec![leaf(1), leaf(new)]), focused);

    let (_, delta) = auth.apply_with_delta(&op).unwrap();
    let delta = delta.expect("a changed layout has an authoritative delta");
    let view = follower.apply_delta(&delta).unwrap();

    assert_eq!(view, vec![ViewEffect::LayoutChanged { tab: 1 }]);
    assert_eq!(follower, auth);
    assert_eq!(follower.active_tab().unwrap().focused, focused);
}

#[test]
fn pin_snapshot_restore_and_interleaved_deltas_preserve_unrelated_layout() {
    let mut auth = two_groups();
    let pane = auth.next_pane_id();
    auth.apply(&SessionOp::SplitPane {
        pane: 1,
        dir: Dir::Row,
        new: pane,
        slot: live("pin-session"),
    })
    .unwrap();
    let mut follower = auth.clone();

    let apply_both = |auth: &mut SessionModel, follower: &mut SessionModel, op| {
        let (_, delta) = auth.apply_with_delta(&op).unwrap();
        follower.apply_delta(&delta.unwrap()).unwrap();
    };
    apply_both(
        &mut auth,
        &mut follower,
        SessionOp::PromotePaneToPin { pane },
    );
    let json = serde_json::to_string(&auth).unwrap();
    let restored: SessionModel = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, auth);
    assert_eq!(
        restored.pins[0].slot.session.as_deref(),
        Some("pin-session")
    );

    // A concurrent tab layout delta lands between pin state changes. Since
    // deltas replay reducer ops, the pin membership and split both survive.
    let unrelated_pane = auth.next_pane_id();
    apply_both(
        &mut auth,
        &mut follower,
        SessionOp::SplitPane {
            pane: 1,
            dir: Dir::Row,
            new: unrelated_pane,
            slot: slot(),
        },
    );
    apply_both(&mut auth, &mut follower, SessionOp::GrowPinStrip);
    apply_both(&mut auth, &mut follower, SessionOp::TogglePinStrip);
    assert_eq!(follower, auth);
    assert!(!follower.pin_strip_visible);
    assert_ne!(
        follower.tab(1).unwrap().1.tree,
        restored.tab(1).unwrap().1.tree
    );
    let (effects, delta) = auth
        .apply_with_delta(&SessionOp::UnpinPane { pane })
        .unwrap();
    assert_eq!(effects.released(), vec![pane]);
    assert_eq!(
        effects
            .authority
            .iter()
            .filter(|effect| matches!(effect, AuthorityEffect::Release { .. }))
            .count(),
        1
    );
    follower.apply_delta(&delta.unwrap()).unwrap();
    assert!(follower.pins.is_empty());
    assert_eq!(follower, auth);

    let old: SessionModel = serde_json::from_str("{}").unwrap();
    assert!(old.pins.is_empty());
    assert!(old.pin_strip_visible);
    assert_eq!(old.pin_strip_ratio, DEFAULT_PIN_STRIP_RATIO);
}

#[test]
fn pin_controls_submit_through_the_replica_request_path() {
    let mut replica = Replica::new(7, two_groups());
    for (op, visible, ratio) in [
        (SessionOp::TogglePinStrip, false, DEFAULT_PIN_STRIP_RATIO),
        (
            SessionOp::GrowPinStrip,
            false,
            DEFAULT_PIN_STRIP_RATIO + 0.04,
        ),
        (SessionOp::ShrinkPinStrip, false, DEFAULT_PIN_STRIP_RATIO),
    ] {
        let submitted = replica.submit(op.clone()).expect("control request applies");
        assert_eq!(submitted.request.op, op);
        assert_eq!(replica.model().pin_strip_visible, visible);
        assert!((replica.model().pin_strip_ratio - ratio).abs() < f32::EPSILON);
    }
}

#[test]
fn pin_changes_resync_after_missed_promotion_and_unpin_deltas() {
    let mut auth = two_groups();
    let pane = auth.next_pane_id();
    auth.apply(&SessionOp::SplitPane {
        pane: 1,
        dir: Dir::Row,
        new: pane,
        slot: slot(),
    })
    .unwrap();
    let mut follower = Replica::new(8, auth.clone());

    // Miss promotion and a strip resize. The resize exposes the revision gap;
    // installing the authority snapshot restores the pin identity and state.
    auth.apply_with_delta(&SessionOp::PromotePaneToPin { pane })
        .unwrap();
    let (_, resize) = auth.apply_with_delta(&SessionOp::GrowPinStrip).unwrap();
    assert!(matches!(
        follower.on_delta(&resize.unwrap()),
        Err(DeltaError::NeedsSnapshot { .. })
    ));
    follower.resync(Resync {
        model: auth.clone(),
        applied: 0,
        ids: Vec::new(),
    });
    assert_eq!(follower.confirmed(), &auth);
    assert_eq!(follower.confirmed().pins[0].pane, pane);
    assert_eq!(
        follower.confirmed().pin_strip_ratio,
        DEFAULT_PIN_STRIP_RATIO + 0.04
    );

    // Miss unpin and another unrelated center-layout update. A fresh snapshot
    // removes the pin without rolling back the other layout change.
    auth.apply_with_delta(&SessionOp::UnpinPane { pane })
        .unwrap();
    let other = auth.next_pane_id();
    let (_, layout) = auth
        .apply_with_delta(&SessionOp::SplitPane {
            pane: 0,
            dir: Dir::Row,
            new: other,
            slot: slot(),
        })
        .unwrap();
    assert!(matches!(
        follower.on_delta(&layout.unwrap()),
        Err(DeltaError::NeedsSnapshot { .. })
    ));
    follower.resync(Resync {
        model: auth.clone(),
        applied: 0,
        ids: Vec::new(),
    });
    assert_eq!(follower.confirmed(), &auth);
    assert!(follower.confirmed().pins.is_empty());
    assert!(follower.confirmed().tab(0).unwrap().1.has_pane(other));
}

#[test]
fn deltas_that_do_not_extend_the_revision_need_a_snapshot() {
    let mut auth = two_groups();
    let mut follower = auth.clone();
    let delta = |auth: &mut SessionModel, op| auth.apply_with_delta(&op).unwrap().1.unwrap();
    let d1 = delta(&mut auth, SessionOp::ActivateGroup { group: 0 });
    let d2 = delta(&mut auth, SessionOp::ActivateGroup { group: 1 });
    let snapshot = follower.clone();
    // A gap: d2 before d1.
    assert_eq!(
        follower.apply_delta(&d2),
        Err(DeltaError::NeedsSnapshot {
            have: follower.rev,
            base_rev: d2.base_rev
        })
    );
    assert_eq!(follower, snapshot);
    follower.apply_delta(&d1).unwrap();
    follower.apply_delta(&d2).unwrap();
    // A replay.
    let after = follower.clone();
    assert!(matches!(
        follower.apply_delta(&d1),
        Err(DeltaError::NeedsSnapshot { .. })
    ));
    assert_eq!(follower, after);
    // A delta whose own revisions disagree (the old second `NeedsSnapshot`
    // branch, now checked before anything is applied) — including overflow.
    let mut lying = d2.clone();
    lying.base_rev = follower.rev;
    lying.rev = follower.rev + 5;
    assert!(matches!(
        follower.apply_delta(&lying),
        Err(DeltaError::NeedsSnapshot { .. })
    ));
    let mut huge = d2.clone();
    huge.base_rev = u64::MAX;
    follower.rev = u64::MAX;
    assert!(matches!(
        follower.apply_delta(&huge),
        Err(DeltaError::NeedsSnapshot { .. })
    ));
    follower.rev = after.rev;
    // An op that changes nothing on this follower but claimed a revision: the
    // follower has diverged, and is left as it was.
    let mut noop = d2.clone();
    noop.base_rev = follower.rev;
    noop.rev = follower.rev + 1;
    noop.op = SessionOp::ActivateGroup {
        group: follower.active().unwrap().id,
    };
    assert!(matches!(
        follower.apply_delta(&noop),
        Err(DeltaError::NeedsSnapshot { .. })
    ));
    // An op that errors on this follower: diverged.
    let mut bad = d2.clone();
    bad.base_rev = follower.rev;
    bad.rev = follower.rev + 1;
    bad.op = SessionOp::ClosePane { pane: 99 };
    assert_eq!(
        follower.apply_delta(&bad),
        Err(DeltaError::Diverged(OpError::UnknownPane(99)))
    );
    assert_eq!(follower, after);
}

#[test]
fn delta_errors_display() {
    assert!(
        DeltaError::NeedsSnapshot {
            have: 1,
            base_rev: 4
        }
        .to_string()
        .contains("needs snapshot")
    );
    assert!(
        DeltaError::Diverged(OpError::EmptyTitle)
            .to_string()
            .contains("did not apply")
    );
}

// ----------------------------------------------------------------- serde

fn every_op() -> Vec<SessionOp> {
    let g = Group::new(
        3,
        "g",
        GroupKind::Terminal,
        "",
        Tab::single(4, "main", 5, live("s")),
    );
    vec![
        SessionOp::AddTab {
            group: 1,
            tab: 2,
            pane: 3,
            title: Some("t".into()),
            slot: PaneSlot {
                tool: Some("lazygit".into()),
                startup_input: Some("x".into()),
                title: Some("n".into()),
                ..slot()
            },
        },
        SessionOp::CloseTab {
            tab: 1,
            policy: ClosePolicy::Exited,
        },
        SessionOp::ClosePane { pane: 1 },
        SessionOp::DetachPane { pane: 1 },
        SessionOp::SplitPane {
            pane: 1,
            dir: Dir::Col,
            new: 2,
            slot: live("a"),
        },
        SessionOp::FocusPane { pane: 1 },
        SessionOp::ActivateStackMember { pane: 1 },
        SessionOp::ResizePane {
            pane: 1,
            dir: Move::Left,
            drag: true,
        },
        SessionOp::SwapPanes { a: 1, b: 2 },
        SessionOp::AnchorPane {
            dragged: 1,
            target: 2,
            side: Side::Top,
        },
        SessionOp::MoveTab {
            tab: 2,
            before: Some(1),
        },
        SessionOp::BreakPaneToTab { pane: 1, tab: 4 },
        SessionOp::MovePaneToTab { pane: 1, tab: 2 },
        SessionOp::SelectTab { group: 1, tab: 2 },
        SessionOp::ActivateGroup { group: 1 },
        SessionOp::AddGroup {
            group: g,
            activate: false,
        },
        SessionOp::CloseGroup {
            group: 1,
            mode: ReleaseMode::Detach,
        },
        SessionOp::RenameTab {
            tab: 1,
            title: "x".into(),
        },
        SessionOp::RenamePane {
            pane: 1,
            title: None,
        },
        SessionOp::RenameGroup {
            group: 1,
            name: "n".into(),
            path: Some("/p".into()),
        },
        SessionOp::ReorderGroups { order: vec![2, 1] },
        SessionOp::SetGroupCreating {
            group: 1,
            creating: true,
        },
        SessionOp::SetDrawer {
            group: 1,
            open: true,
            occupant: Some("tool:yazi".into()),
        },
        SessionOp::SetDrawerSession {
            group: 1,
            expected_worktree: None,
            occupant: None,
            selection_generation: 0,
            session_generation: 0,
            expected_session: None,
            session: Some("drawer-session".into()),
        },
        SessionOp::SetPaneSession {
            pane: 1,
            session: "s".into(),
        },
        SessionOp::RespawnPane { pane: 1 },
        layout(1, row(vec![leaf(1), stack(&[2, 3], 1)]), 2),
    ]
}

#[test]
fn drawer_open_hide_reopen_keeps_the_worktree_session_and_replicates() {
    let mut authority = two_groups();
    let mut desktop = authority.clone();
    let mut tui = authority.clone();
    let group = authority.active().unwrap().id;

    let (_, drawer_delta) = authority
        .apply_with_delta(&SessionOp::SetDrawer {
            group,
            open: true,
            occupant: Some("files".into()),
        })
        .unwrap();
    let drawer_delta = drawer_delta.unwrap();
    desktop.apply_delta(&drawer_delta).unwrap();
    tui.apply_delta(&drawer_delta).unwrap();

    let repeated_open_revision = authority.rev;
    let (effects, delta) = authority
        .apply_with_delta(&SessionOp::SetDrawer {
            group,
            open: true,
            occupant: Some("files".into()),
        })
        .unwrap();
    assert_eq!(effects, Effects::default());
    assert!(delta.is_none());
    assert_eq!(authority.rev, repeated_open_revision);

    let selected_occupant = authority.group(group).unwrap().drawer.occupant.clone();
    let selection_generation = authority.group(group).unwrap().drawer.selection_generation;
    let (effects, delta) = authority
        .apply_with_delta(&SessionOp::SetDrawerSession {
            group,
            expected_worktree: None,
            occupant: selected_occupant.clone(),
            selection_generation,
            session_generation: authority.group(group).unwrap().drawer.session_generation,
            expected_session: None,
            session: Some("drawer-pty".into()),
        })
        .unwrap();
    assert!(effects.persists());
    let delta = delta.unwrap();
    desktop.apply_delta(&delta).unwrap();
    tui.apply_delta(&delta).unwrap();

    for (open, occupant) in [(false, None), (true, None)] {
        let op = SessionOp::SetDrawer {
            group,
            open,
            occupant: occupant.map(str::to_owned),
        };
        let (_, delta) = authority.apply_with_delta(&op).unwrap();
        let delta = delta.unwrap();
        desktop.apply_delta(&delta).unwrap();
        tui.apply_delta(&delta).unwrap();
        let drawer = &authority.group(group).unwrap().drawer;
        assert_eq!(drawer.open, open);
        assert_eq!(drawer.occupant.as_deref(), selected_occupant.as_deref());
        assert_eq!(drawer.session.as_deref(), Some("drawer-pty"));
        assert_eq!(desktop, authority);
        assert_eq!(tui, authority);
    }
}

#[test]
fn drawer_session_identity_is_authority_only() {
    assert!(
        SessionOp::SetDrawerSession {
            group: 1,
            expected_worktree: None,
            occupant: None,
            selection_generation: 0,
            session_generation: 0,
            expected_session: None,
            session: Some("drawer-pty".into()),
        }
        .names_session()
    );
    assert!(
        !SessionOp::SetDrawer {
            group: 1,
            open: true,
            occupant: Some("files".into()),
        }
        .names_session()
    );
}

#[test]
fn drawer_occupant_change_rejects_late_session_and_replicates_current_owner() {
    let mut authority = two_groups();
    let mut desktop = authority.clone();
    let mut tui = authority.clone();
    let group = authority.active().unwrap().id;

    let apply_to_all = |authority: &mut SessionModel,
                        desktop: &mut SessionModel,
                        tui: &mut SessionModel,
                        op: SessionOp| {
        let (_, delta) = authority.apply_with_delta(&op).unwrap();
        let delta = delta.unwrap();
        desktop.apply_delta(&delta).unwrap();
        tui.apply_delta(&delta).unwrap();
    };

    apply_to_all(
        &mut authority,
        &mut desktop,
        &mut tui,
        SessionOp::SetDrawer {
            group,
            open: true,
            occupant: Some("files".into()),
        },
    );
    apply_to_all(
        &mut authority,
        &mut desktop,
        &mut tui,
        SessionOp::SetDrawer {
            group,
            open: true,
            occupant: Some("tool:yazi".into()),
        },
    );
    let yazi_generation = authority.group(group).unwrap().drawer.selection_generation;
    let before_late_result = authority.clone();
    let files_generation = authority.group(group).unwrap().drawer.selection_generation;
    assert_eq!(
        authority.apply_with_delta(&SessionOp::SetDrawerSession {
            group,
            expected_worktree: None,
            occupant: Some("files".into()),
            selection_generation: files_generation,
            session_generation: authority.group(group).unwrap().drawer.session_generation,
            expected_session: None,
            session: Some("late-files-pty".into()),
        }),
        Err(OpError::DrawerOccupantConflict(group))
    );
    assert_eq!(authority, before_late_result);

    let yazi_session_generation = authority.group(group).unwrap().drawer.session_generation;
    apply_to_all(
        &mut authority,
        &mut desktop,
        &mut tui,
        SessionOp::SetDrawerSession {
            group,
            expected_worktree: None,
            occupant: Some("tool:yazi".into()),
            selection_generation: yazi_generation,
            session_generation: yazi_session_generation,
            expected_session: None,
            session: Some("yazi-pty".into()),
        },
    );
    assert_eq!(desktop, authority);
    assert_eq!(tui, authority);
    assert_eq!(
        authority.group(group).unwrap().drawer.session.as_deref(),
        Some("yazi-pty")
    );
}

#[test]
fn drawer_selection_generation_and_expected_session_reject_stale_updates() {
    let mut authority = two_groups();
    let group = authority.active().unwrap().id;
    let select = |authority: &mut SessionModel, occupant: &str| {
        authority
            .apply(&SessionOp::SetDrawer {
                group,
                open: true,
                occupant: Some(occupant.into()),
            })
            .unwrap();
    };

    select(&mut authority, "files");
    let old_generation = authority.group(group).unwrap().drawer.selection_generation;
    select(&mut authority, "tool:yazi");
    select(&mut authority, "files");
    let current_generation = authority.group(group).unwrap().drawer.selection_generation;
    assert_ne!(old_generation, current_generation);

    // The old launch result arrives after selecting away and back, but before
    // the replacement PTY is attached. All guards except the generation match.
    let before_stale_launch = authority.clone();
    assert_eq!(
        authority.apply(&SessionOp::SetDrawerSession {
            group,
            expected_worktree: None,
            occupant: Some("files".into()),
            selection_generation: old_generation,
            session_generation: authority.group(group).unwrap().drawer.session_generation,
            expected_session: None,
            session: Some("stale-files-pty".into()),
        }),
        Err(OpError::DrawerOccupantConflict(group))
    );
    assert_eq!(authority, before_stale_launch);

    let current_launch = SessionOp::SetDrawerSession {
        group,
        expected_worktree: None,
        occupant: Some("files".into()),
        selection_generation: current_generation,
        session_generation: authority.group(group).unwrap().drawer.session_generation,
        expected_session: None,
        session: Some("current-files-pty".into()),
    };
    authority.apply(&current_launch).unwrap();

    let before_stale_clear = authority.clone();
    assert_eq!(
        authority.apply(&SessionOp::SetDrawerSession {
            group,
            expected_worktree: None,
            occupant: Some("files".into()),
            selection_generation: current_generation,
            session_generation: authority.group(group).unwrap().drawer.session_generation,
            expected_session: Some("old-files-pty".into()),
            session: None,
        }),
        Err(OpError::DrawerOccupantConflict(group))
    );
    assert_eq!(authority, before_stale_clear);
    assert_eq!(
        authority.group(group).unwrap().drawer.session.as_deref(),
        Some("current-files-pty")
    );
}

#[test]
fn drawer_session_generation_rejects_launch_after_attach_and_clear() {
    let mut authority = two_groups();
    let group = authority.active().unwrap().id;
    authority
        .apply(&SessionOp::SetDrawer {
            group,
            open: true,
            occupant: Some("files".into()),
        })
        .unwrap();
    let drawer = &authority.group(group).unwrap().drawer;
    let selected_occupant = drawer.occupant.clone();
    let selection_generation = drawer.selection_generation;
    let launch_generation = drawer.session_generation;
    authority
        .apply(&SessionOp::SetDrawerSession {
            group,
            expected_worktree: None,
            occupant: selected_occupant.clone(),
            selection_generation,
            session_generation: launch_generation,
            expected_session: None,
            session: Some("new-files-pty".into()),
        })
        .unwrap();

    let attached_generation = authority.group(group).unwrap().drawer.session_generation;
    authority
        .apply(&SessionOp::SetDrawerSession {
            group,
            expected_worktree: None,
            occupant: selected_occupant.clone(),
            selection_generation,
            session_generation: attached_generation,
            expected_session: Some("new-files-pty".into()),
            session: None,
        })
        .unwrap();

    let before_stale_launch = authority.clone();
    assert_eq!(
        authority.apply(&SessionOp::SetDrawerSession {
            group,
            expected_worktree: None,
            occupant: selected_occupant,
            selection_generation,
            session_generation: launch_generation,
            expected_session: None,
            session: Some("stale-files-pty".into()),
        }),
        Err(OpError::DrawerOccupantConflict(group))
    );
    assert_eq!(authority, before_stale_launch);
    assert_eq!(
        authority.group(group).unwrap().drawer.session_generation,
        launch_generation + 2
    );
}

#[test]
fn drawer_switch_releases_old_pty_and_group_close_uses_release_mode() {
    let mut authority = two_groups();
    let group = authority.active().unwrap().id;
    authority
        .apply(&SessionOp::SetDrawer {
            group,
            open: true,
            occupant: Some("files".into()),
        })
        .unwrap();
    let drawer = &authority.group(group).unwrap().drawer;
    let selected_occupant = drawer.occupant.clone();
    authority
        .apply(&SessionOp::SetDrawerSession {
            group,
            expected_worktree: None,
            occupant: selected_occupant,
            selection_generation: drawer.selection_generation,
            session_generation: drawer.session_generation,
            expected_session: None,
            session: Some("files-pty".into()),
        })
        .unwrap();

    let switch = authority
        .apply(&SessionOp::SetDrawer {
            group,
            open: true,
            occupant: Some("tool:yazi".into()),
        })
        .unwrap();
    assert!(switch.authority.contains(&AuthorityEffect::ReleaseDrawer {
        group,
        session: "files-pty".into(),
        mode: ReleaseMode::Kill,
    }));
    assert_eq!(authority.group(group).unwrap().drawer.session, None);

    let drawer = &authority.group(group).unwrap().drawer;
    let selected_occupant = drawer.occupant.clone();
    authority
        .apply(&SessionOp::SetDrawerSession {
            group,
            expected_worktree: None,
            occupant: selected_occupant,
            selection_generation: drawer.selection_generation,
            session_generation: drawer.session_generation,
            expected_session: None,
            session: Some("yazi-pty".into()),
        })
        .unwrap();
    authority
        .apply(&SessionOp::SetDrawer {
            group,
            open: false,
            occupant: None,
        })
        .unwrap();

    let close = authority
        .apply(&SessionOp::CloseGroup {
            group,
            mode: ReleaseMode::Detach,
        })
        .unwrap();
    assert!(close.authority.contains(&AuthorityEffect::ReleaseDrawer {
        group,
        session: "yazi-pty".into(),
        mode: ReleaseMode::Detach,
    }));
}

#[test]
fn drawer_ops_reject_unknown_groups_and_oversized_occupants() {
    let mut model = two_groups();
    assert_eq!(
        err(
            &mut model,
            SessionOp::SetDrawer {
                group: 99,
                open: true,
                occupant: None,
            },
        ),
        OpError::UnknownGroup(99)
    );
    assert_eq!(
        err(
            &mut model,
            SessionOp::SetDrawer {
                group: 1,
                open: true,
                occupant: Some("x".repeat(MAX_TEXT_LEN + 1)),
            },
        ),
        OpError::TextTooLong
    );
}

#[test]
fn ops_requests_and_replies_round_trip_through_json() {
    let ops = every_op();
    // Every op is covered once, by name.
    let mut names: Vec<&str> = ops.iter().map(SessionOp::name).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), ops.len());
    for op in ops {
        let json = serde_json::to_string(&op).unwrap();
        assert_eq!(
            serde_json::from_str::<SessionOp>(&json).unwrap(),
            op,
            "{json}"
        );
        assert!(
            json.contains(&format!("\"op\":\"{}\"", op.name())),
            "{json}"
        );
        let req = OpRequest {
            origin: origin(9, 3),
            base_rev: 7,
            op,
        };
        let json = serde_json::to_string(&req).unwrap();
        assert_eq!(serde_json::from_str::<OpRequest>(&json).unwrap(), req);
    }
    let delta = SessionDelta {
        base_rev: 1,
        rev: 2,
        op: SessionOp::FocusPane { pane: 1 },
        origin: Some(origin(1, 1)),
        ids: vec![IdBinding {
            kind: IdKind::Pane,
            local: LOCAL_ID_BASE,
            id: 5,
        }],
    };
    let json = serde_json::to_string(&delta).unwrap();
    assert_eq!(serde_json::from_str::<SessionDelta>(&json).unwrap(), delta);
    // A client-less delta stays small and old payloads still parse.
    let plain = SessionDelta {
        origin: None,
        ids: vec![],
        ..delta
    };
    let json = serde_json::to_string(&plain).unwrap();
    assert!(!json.contains("origin") && !json.contains("ids"), "{json}");
    assert_eq!(serde_json::from_str::<SessionDelta>(&json).unwrap(), plain);
    let ack = Ack {
        origin: origin(1, 2),
        rev: 3,
        ids: vec![],
    };
    let s = serde_json::to_string(&ack).unwrap();
    assert_eq!(serde_json::from_str::<Ack>(&s).unwrap(), ack);
    let rejected = Rejected {
        origin: origin(1, 2),
        error: OpError::PaneLimit { tab: 4 },
    };
    let s = serde_json::to_string(&rejected).unwrap();
    assert_eq!(serde_json::from_str::<Rejected>(&s).unwrap(), rejected);
}

#[test]
fn op_defaults_keep_old_payloads_working() {
    let op: SessionOp = serde_json::from_str(r#"{"op":"close_tab","tab":1}"#).unwrap();
    assert_eq!(op, close_tab(1));
    let op: SessionOp = serde_json::from_str(r#"{"op":"close_group","group":1}"#).unwrap();
    assert_eq!(
        op,
        SessionOp::CloseGroup {
            group: 1,
            mode: ReleaseMode::Kill
        }
    );
    let op: SessionOp =
        serde_json::from_str(r#"{"op":"resize_pane","pane":1,"dir":"Left"}"#).unwrap();
    assert_eq!(
        op,
        SessionOp::ResizePane {
            pane: 1,
            dir: Move::Left,
            drag: false
        }
    );
    let op: SessionOp =
        serde_json::from_str(r#"{"op":"add_group","group":{"id":1,"name":"g","tabs":[]}}"#)
            .unwrap();
    assert!(matches!(op, SessionOp::AddGroup { activate: true, .. }));
    // The ops that were removed are gone from the vocabulary, not silently accepted.
    for gone in ["close_focused", "cycle_tab", "set_grow", "set_pane_slot"] {
        assert!(
            serde_json::from_str::<SessionOp>(&format!(r#"{{"op":"{gone}"}}"#)).is_err(),
            "{gone}"
        );
    }
}

pub(super) fn all_errors() -> Vec<OpError> {
    vec![
        OpError::UnknownGroup(1),
        OpError::UnknownTab(2),
        OpError::UnknownPane(3),
        OpError::IdNotFresh {
            kind: IdKind::Pane,
            id: 1,
            next: 2,
        },
        OpError::ReservedId {
            kind: IdKind::Tab,
            id: u32::MAX,
        },
        OpError::DuplicateGroupName("g".into()),
        OpError::LastPane { tab: 1 },
        OpError::LastTab { group: 1 },
        OpError::PaneLimit { tab: 1 },
        OpError::NotSplittable(1),
        OpError::NotRemovable(1),
        OpError::CrossTab { a: 1, b: 2 },
        OpError::NoActiveTab,
        OpError::EmptyTitle,
        OpError::TextTooLong,
        OpError::UnresolvedId {
            kind: IdKind::Group,
            id: LOCAL_ID_BASE,
        },
        OpError::IdSpaceExhausted(IdKind::Tab),
        OpError::NotLocalId {
            kind: IdKind::Pane,
            id: 4,
        },
        OpError::UnknownLocalId(LOCAL_ID_BASE),
        OpError::LocalIdReused(LOCAL_ID_BASE),
        OpError::TooManyLocalIds,
        OpError::SessionInUse("s".into()),
        OpError::SessionConflict(1),
        OpError::DrawerOccupantConflict(1),
        OpError::AuthorityOnly,
        OpError::TabLimit { group: 1 },
        OpError::GroupLimit,
        OpError::BadOrder,
        OpError::RevisionExhausted,
        OpError::Malformed(Violation::EmptyGroup(1)),
        OpError::NoEffect(NoEffect::SamePane),
        OpError::NoEffect(NoEffect::AtLimit),
        OpError::NoEffect(NoEffect::NoTarget),
        OpError::NoEffect(NoEffect::NotRearrangeable),
    ]
}

pub(super) fn all_violations() -> Vec<Violation> {
    vec![
        Violation::UnsupportedSchema(9),
        Violation::ActiveGroupOutOfRange { active: 3, len: 1 },
        Violation::DuplicateGroupName("g".into()),
        Violation::EmptyGroup(1),
        Violation::ActiveTabOutOfRange {
            group: 1,
            active: 3,
            len: 1,
        },
        Violation::DuplicateId {
            kind: IdKind::Group,
            id: 1,
        },
        Violation::ReservedId {
            kind: IdKind::Tab,
            id: u32::MAX,
        },
        Violation::MalformedTree {
            tab: 1,
            fault: TreeFault::EmptySplit,
        },
        Violation::LeafWithoutSlot { tab: 1, pane: 2 },
        Violation::SlotWithoutLeaf { tab: 1, pane: 2 },
        Violation::FocusNotLive { tab: 1, pane: 2 },
        Violation::CounterBehind {
            kind: IdKind::Pane,
            next: 1,
            used: 5,
        },
        Violation::CounterOverflow {
            kind: IdKind::Pane,
            next: u32::MAX,
        },
        Violation::DuplicateSession("s".into()),
        Violation::EmptyGroupName(1),
        Violation::EmptyTabTitle(1),
        Violation::TextTooLong,
        Violation::TooManyGroups(5000),
        Violation::TooManyTabs(1),
        Violation::TooManyPanes(1),
        Violation::StaleWorkspaceActive("w".into()),
    ]
}

#[test]
fn errors_and_violations_display_and_round_trip() {
    let mut shown = std::collections::BTreeSet::new();
    for e in all_errors() {
        let s = e.to_string();
        assert!(!s.is_empty());
        shown.insert(s);
        let json = serde_json::to_string(&e).unwrap();
        assert_eq!(serde_json::from_str::<OpError>(&json).unwrap(), e, "{json}");
    }
    assert_eq!(shown.len(), all_errors().len(), "every message is distinct");
    let mut shown = std::collections::BTreeSet::new();
    for v in all_violations() {
        shown.insert(v.to_string());
        let json = serde_json::to_string(&v).unwrap();
        assert_eq!(
            serde_json::from_str::<Violation>(&json).unwrap(),
            v,
            "{json}"
        );
    }
    assert_eq!(shown.len(), all_violations().len());
    for k in [IdKind::Group, IdKind::Tab, IdKind::Pane] {
        assert!(!k.to_string().is_empty());
    }
}

// --------------------------------------------------------------- replica

fn net(clients: &[ClientId]) -> Net {
    Net::new(two_groups(), clients)
}

#[test]
fn submit_predicts_at_once_and_sends_a_request() {
    let mut n = net(&[1]);
    let l = n.client(1).mint_pane().unwrap();
    let sent = n
        .client(1)
        .submit(SessionOp::SplitPane {
            pane: 1,
            dir: Dir::Row,
            new: l,
            slot: slot(),
        })
        .unwrap();
    // The prediction shows the new pane (under its placeholder) already.
    assert_eq!(sent.request.origin, origin(1, 1));
    assert_eq!(sent.request.base_rev, n.auth.rev);
    assert!(sent.view.contains(&ViewEffect::LayoutChanged { tab: 1 }));
    let auth = n.auth.clone();
    let r = n.client(1);
    assert_eq!(r.pending(), 1);
    assert!(r.model().pane(l).is_some());
    assert_eq!(r.model().validate_predicted(), Ok(()));
    assert!(
        r.model().validate().is_err(),
        "a placeholder is not an authoritative id"
    );
    assert_eq!(r.confirmed(), &auth, "the confirmed model has not moved");
    // The prediction refuses what it already knows is wrong; nothing is queued.
    assert_eq!(
        r.submit(SessionOp::ClosePane { pane: 99 }).unwrap_err(),
        OpError::UnknownPane(99)
    );
    assert_eq!(r.pending(), 1);
}

#[test]
fn the_authority_numbers_the_placeholder_and_the_client_learns_it() {
    let mut n = net(&[1]);
    let l = n.client(1).mint_pane().unwrap();
    n.submit(
        1,
        SessionOp::SplitPane {
            pane: 1,
            dir: Dir::Row,
            new: l,
            slot: slot(),
        },
    )
    .unwrap();
    assert!(n.serve(1));
    // The delta carries the binding; the client rewrites its prediction.
    let delta = match n.inbox_front(1) {
        Msg::Delta(d) => d,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        delta.ids,
        vec![IdBinding {
            kind: IdKind::Pane,
            local: l,
            id: 2
        }]
    );
    let update = n.client(1).on_delta(&delta).unwrap();
    assert_eq!(update.bound, delta.ids);
    assert!(update.dropped.is_empty());
    assert_eq!(n.client(1).pending(), 0);
    assert_eq!(n.client(1).model().pane(2).map(|_| ()), Some(()));
    assert!(n.client(1).model().pane(l).is_none());
    assert_eq!(
        n.client(1).translate(l),
        l,
        "aliases are not kept once nothing is in flight"
    );
    n.pop_front(1);
    n.assert_converged();
}

#[test]
fn ops_pipelined_on_a_placeholder_are_rewritten_when_it_is_numbered() {
    let mut n = net(&[1]);
    let l = n.client(1).mint_pane().unwrap();
    n.submit(
        1,
        SessionOp::SplitPane {
            pane: 1,
            dir: Dir::Row,
            new: l,
            slot: slot(),
        },
    )
    .unwrap();
    // Before any answer, act on the pane that does not exist yet.
    n.submit(
        1,
        SessionOp::ResizePane {
            pane: l,
            dir: Move::Left,
            drag: false,
        },
    )
    .unwrap();
    n.submit(
        1,
        SessionOp::RenamePane {
            pane: l,
            title: Some("new".into()),
        },
    )
    .unwrap();
    assert_eq!(n.client(1).model().pane(l).map(|_| ()), Some(()));
    n.drain();
    n.assert_converged();
    assert_eq!(n.rejected, 0);
    assert_eq!(tab_of(&n.auth, 2).panes[&2].title.as_deref(), Some("new"));
}

#[test]
fn two_clients_that_split_at_once_both_get_a_pane_and_neither_is_confused() {
    let mut n = net(&[1, 2]);
    let (a, b) = (
        n.client(1).mint_pane().unwrap(),
        n.client(2).mint_pane().unwrap(),
    );
    assert_eq!(a, b, "both clients minted the same placeholder");
    n.submit(
        1,
        SessionOp::SplitPane {
            pane: 1,
            dir: Dir::Row,
            new: a,
            slot: slot(),
        },
    )
    .unwrap();
    n.submit(
        2,
        SessionOp::SplitPane {
            pane: 1,
            dir: Dir::Col,
            new: b,
            slot: slot(),
        },
    )
    .unwrap();
    // Interleave: authority takes client 2's op first.
    assert!(n.serve(2) && n.serve(1));
    n.drain();
    n.assert_converged();
    assert_eq!(tab_of(&n.auth, 1).panes.len(), 3);
    assert_eq!(n.rejected, 0);
}

#[test]
fn a_rejected_op_rolls_the_prediction_back_by_rebuilding() {
    let mut n = net(&[1, 2]);
    let l = n.client(1).mint_pane().unwrap();
    // Client 1 splits pane 1; before it reaches the authority, client 2 closes
    // pane 1's tab... which is its only tab, so close the whole group instead.
    n.submit(
        1,
        SessionOp::SplitPane {
            pane: 1,
            dir: Dir::Row,
            new: l,
            slot: slot(),
        },
    )
    .unwrap();
    n.submit(
        2,
        SessionOp::CloseGroup {
            group: 1,
            mode: ReleaseMode::Kill,
        },
    )
    .unwrap();
    assert!(n.serve(2));
    assert!(n.serve(1), "the authority refuses it");
    assert_eq!(n.rejected, 1);
    // Client 1 first hears the group closed: its in-flight split no longer
    // applies, so the prediction drops it (and says so)...
    let Msg::Delta(d) = n.inbox_front(1) else {
        panic!()
    };
    let update = n.client(1).on_delta(&d).unwrap();
    assert_eq!(update.dropped.len(), 1);
    assert_eq!(update.dropped[0].0, 1);
    let confirmed = n.client(1).confirmed().clone();
    assert_eq!(n.client(1).model(), &confirmed);
    n.pop_front(1);
    // ...then the refusal retires it.
    let Msg::Rejected(r) = n.inbox_front(1) else {
        panic!()
    };
    assert_eq!(r.error, OpError::UnknownPane(1));
    n.client(1).on_rejected(&r);
    assert_eq!(n.client(1).pending(), 0);
    n.pop_front(1);
    n.drain();
    n.assert_converged();
}

#[test]
fn a_rejection_with_ops_still_behind_it_replays_the_rest() {
    let mut n = net(&[1, 2]);
    let l = n.client(1).mint_pane().unwrap();
    let rename = |group, name: &str| SessionOp::RenameGroup {
        group,
        name: name.into(),
        path: None,
    };
    n.submit(1, rename(1, "clash")).unwrap();
    n.submit(
        1,
        SessionOp::SplitPane {
            pane: 1,
            dir: Dir::Row,
            new: l,
            slot: slot(),
        },
    )
    .unwrap();
    n.submit(2, rename(0, "clash")).unwrap();
    // Client 2 gets there first, so client 1's rename is refused and its split
    // (queued behind it) still lands.
    assert!(n.serve(2) && n.serve(1) && n.serve(1));
    assert_eq!(n.rejected, 1);
    n.drain();
    n.assert_converged();
    assert_eq!(n.auth.group(0).unwrap().name, "clash");
    assert_eq!(n.auth.group(1).unwrap().name, "app/feat");
    assert_eq!(tab_of(&n.auth, 1).panes.len(), 2);
}

#[test]
fn a_change_that_needs_no_delta_is_acknowledged() {
    let mut n = net(&[1]);
    n.submit(1, SessionOp::FocusPane { pane: 1 }).unwrap();
    assert_eq!(n.client(1).pending(), 1);
    n.drain();
    assert_eq!(n.client(1).pending(), 0, "the ack retired it");
    n.assert_converged();
}

#[test]
fn another_clients_delta_does_not_retire_my_pending_op() {
    let mut n = net(&[1, 2]);
    n.submit(1, SessionOp::ActivateGroup { group: 0 }).unwrap();
    n.submit(
        2,
        SessionOp::RenameTab {
            tab: 0,
            title: "x".into(),
        },
    )
    .unwrap();
    assert!(n.serve(2));
    assert!(n.deliver(1));
    assert_eq!(n.client(1).pending(), 1);
    n.drain();
    n.assert_converged();
}

#[test]
fn a_gap_needs_a_snapshot_and_the_resync_replays_what_is_still_in_flight() {
    let mut n = net(&[1, 2]);
    n.submit(
        2,
        SessionOp::RenameTab {
            tab: 0,
            title: "a".into(),
        },
    )
    .unwrap();
    n.submit(
        2,
        SessionOp::RenameTab {
            tab: 0,
            title: "b".into(),
        },
    )
    .unwrap();
    assert!(n.serve(2) && n.serve(2));
    // Client 1 loses the first delta.
    n.pop_front(1);
    let Msg::Delta(d) = n.inbox_front(1) else {
        panic!()
    };
    assert!(matches!(
        n.client(1).on_delta(&d),
        Err(DeltaError::NeedsSnapshot { .. })
    ));
    // An op of its own is in flight while it resyncs, and not in the snapshot.
    n.submit(
        1,
        SessionOp::RenameTab {
            tab: 1,
            title: "mine".into(),
        },
    )
    .unwrap();
    let auth = n.auth.clone();
    let update = n.client(1).resync(Resync {
        model: auth.clone(),
        applied: 0,
        ids: vec![],
    });
    assert_eq!(update.view, vec![ViewEffect::GroupsChanged]);
    assert_eq!(n.client(1).confirmed(), &auth);
    assert_eq!(n.client(1).model().tab(1).unwrap().1.title, "mine");
    assert_eq!(n.client(1).pending(), 1);
    // An op the snapshot already includes is not replayed.
    n.client(1).resync(Resync {
        model: auth,
        applied: 1,
        ids: vec![],
    });
    assert_eq!(n.client(1).pending(), 0);
}

#[test]
fn the_replica_bounds_what_it_will_queue_and_mint() {
    let mut n = net(&[1]);
    let r = n.client(1);
    for _ in 0..MAX_PENDING {
        r.submit(SessionOp::FocusPane { pane: 1 }).unwrap();
    }
    assert_eq!(
        r.submit(SessionOp::FocusPane { pane: 1 }).unwrap_err(),
        OpError::TooManyLocalIds
    );
    // An op built elsewhere with a placeholder near the top raises the
    // counter past it, and the id space then runs out rather than wrapping.
    let mut r = Replica::new(1, two_groups());
    r.submit(SessionOp::SplitPane {
        pane: 1,
        dir: Dir::Row,
        new: u32::MAX - 2,
        slot: slot(),
    })
    .unwrap();
    assert_eq!(r.mint_pane(), Err(OpError::IdSpaceExhausted(IdKind::Pane)));
    assert_eq!(r.mint_tab(), Err(OpError::IdSpaceExhausted(IdKind::Tab)));
    assert_eq!(
        r.mint_group(),
        Err(OpError::IdSpaceExhausted(IdKind::Group))
    );
    assert_eq!(r.client(), 1);
    // Fresh replicas mint distinct placeholders in the placeholder range.
    let mut r = Replica::new(2, SessionModel::new());
    let ids = [
        r.mint_group().unwrap(),
        r.mint_tab().unwrap(),
        r.mint_pane().unwrap(),
    ];
    assert!(ids.iter().all(|i| is_local_id(*i)) && ids[0] != ids[1] && ids[1] != ids[2]);
}
