use super::*;
use thegn_ui_core::center::Move;
use thegn_ui_core::session::{
    ClosePolicy, DrawerAttachment, DrawerPlan, MAX_PANES_PER_TAB, ReleaseMode, SessionOp,
};

/// A host with one group `/w` holding one tab with one pane, shown.
fn host_with_group() -> (SessionHost, GroupId, TabId, PaneId) {
    let mut h = SessionHost::local();
    let ids = NextIds {
        group: h.mint_group().unwrap(),
        tab: h.mint_tab().unwrap(),
        pane: h.mint_pane().unwrap(),
    };
    let group = worktree_group(ids, "/w", "/repo", false, PaneSlot::default());
    let out = h
        .submit(SessionOp::AddGroup {
            group,
            activate: true,
        })
        .unwrap();
    let (g, t, p) = (out.real(ids.group), out.real(ids.tab), out.real(ids.pane));
    h.navigate(Navigate::Tab { group: g, tab: t });
    (h, g, t, p)
}

fn split(h: &mut SessionHost, pane: PaneId, dir: Dir) -> PaneId {
    let new = h.mint_pane().unwrap();
    let out = h
        .submit(SessionOp::SplitPane {
            pane,
            dir,
            new,
            slot: PaneSlot::default(),
        })
        .unwrap();
    let new = out.real(new);
    h.navigate(Navigate::ClickPane(new));
    new
}

#[test]
fn ids_start_at_one_and_a_placeholder_becomes_the_real_id() {
    let mut h = SessionHost::local();
    let (g, t, p) = (
        h.mint_group().unwrap(),
        h.mint_tab().unwrap(),
        h.mint_pane().unwrap(),
    );
    assert!(
        thegn_ui_core::session::is_local_id(p),
        "a client only ever names placeholders"
    );
    let ids = NextIds {
        group: g,
        tab: t,
        pane: p,
    };
    let out = h
        .submit(SessionOp::AddGroup {
            group: worktree_group(ids, "/w", "/r", false, PaneSlot::default()),
            activate: true,
        })
        .unwrap();
    assert_eq!((out.real(g), out.real(t), out.real(p)), (1, 1, 1));
    assert_eq!(
        h.model().groups[0].tabs[0]
            .panes
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        [1]
    );
    assert!(
        h.model().validate().is_ok(),
        "an authoritative model has no placeholders"
    );
}

#[test]
fn the_prediction_and_the_confirmed_model_agree_after_a_round_trip() {
    let (mut h, _, _, p) = host_with_group();
    split(&mut h, p, Dir::Row);
    assert_eq!(h.model(), h.replica.confirmed());
    assert_eq!(
        h.model(),
        &h.authority.snapshot(),
        "the replica holds exactly what the authority does"
    );
    assert_eq!(h.replica.pending(), 0, "nothing is left in flight");
}

#[test]
fn a_refused_op_leaves_the_model_as_it_was() {
    let (mut h, _, _, _) = host_with_group();
    let before = h.model().clone();
    let new = h.mint_pane().unwrap();
    let err = h.submit(SessionOp::SplitPane {
        pane: 999,
        dir: Dir::Row,
        new,
        slot: PaneSlot::default(),
    });
    assert!(matches!(err, Err(OpError::UnknownPane(999))), "{err:?}");
    assert_eq!(h.model(), &before);
    assert_eq!(h.replica.pending(), 0, "the refused op is not left queued");
}

#[test]
fn the_tab_limit_is_a_refusal_not_a_panic() {
    let (mut h, _, _, mut p) = host_with_group();
    for _ in 1..MAX_PANES_PER_TAB {
        p = split(&mut h, p, Dir::Row);
    }
    let new = h.mint_pane().unwrap();
    let err = h.submit(SessionOp::SplitPane {
        pane: p,
        dir: Dir::Col,
        new,
        slot: PaneSlot::default(),
    });
    assert!(matches!(err, Err(OpError::PaneLimit { .. })), "{err:?}");
}

#[test]
fn the_authority_asks_for_a_spawn_when_a_pane_appears_in_the_active_tab() {
    let (mut h, g, _, _) = host_with_group();
    let (tab, pane) = (h.mint_tab().unwrap(), h.mint_pane().unwrap());
    let out = h
        .submit(SessionOp::AddTab {
            group: g,
            tab,
            pane,
            title: None,
            slot: PaneSlot::default(),
        })
        .unwrap();
    let real = out.real(pane);
    assert!(
        out.authority
            .iter()
            .any(|e| matches!(e, AuthorityEffect::Spawn { pane, .. } if *pane == real)),
        "{:?}",
        out.authority
    );
    assert_eq!(
        out.persist(),
        Some(false),
        "a new tab is saved once things go quiet"
    );
}

#[test]
fn closing_a_pane_releases_it_and_asks_for_a_save_now() {
    let (mut h, _, _, p) = host_with_group();
    let q = split(&mut h, p, Dir::Row);
    let out = h.submit(SessionOp::ClosePane { pane: q }).unwrap();
    assert!(out.authority.iter().any(|e| matches!(e, AuthorityEffect::Release { pane, mode: ReleaseMode::Kill, .. } if *pane == q)));
    assert_eq!(out.persist(), Some(true));
    assert!(!h.model().groups[0].tabs[0].has_pane(q));
}

#[test]
fn only_the_authority_may_name_a_session() {
    let (mut h, g, _, _) = host_with_group();
    let (tab, pane) = (h.mint_tab().unwrap(), h.mint_pane().unwrap());
    let slot = PaneSlot {
        session: Some("s-1".into()),
        ..PaneSlot::default()
    };
    let err = h.submit(SessionOp::AddTab {
        group: g,
        tab,
        pane,
        title: None,
        slot: slot.clone(),
    });
    assert!(
        matches!(err, Err(OpError::AuthorityOnly)),
        "a client cannot attach a session it names: {err:?}"
    );
    let ids = h.next_ids();
    let out = h
        .author(SessionOp::AddTab {
            group: g,
            tab: ids.tab,
            pane: ids.pane,
            title: None,
            slot,
        })
        .unwrap();
    assert!(out.changed());
    let (_, t) = h.model().tab(ids.tab).unwrap();
    assert_eq!(t.panes[&ids.pane].session.as_deref(), Some("s-1"));
}

#[test]
fn a_session_is_attached_to_one_pane_only() {
    let (mut h, g, _, _) = host_with_group();
    let slot = |s: &str| PaneSlot {
        session: Some(s.into()),
        ..PaneSlot::default()
    };
    let ids = h.next_ids();
    h.author(SessionOp::AddTab {
        group: g,
        tab: ids.tab,
        pane: ids.pane,
        title: None,
        slot: slot("dup"),
    })
    .unwrap();
    let ids = h.next_ids();
    let err = h.author(SessionOp::AddTab {
        group: g,
        tab: ids.tab,
        pane: ids.pane,
        title: None,
        slot: slot("dup"),
    });
    assert!(matches!(err, Err(OpError::SessionInUse(_))), "{err:?}");
}

#[test]
fn concurrent_drawer_requests_share_one_launch_and_adopt_its_winning_session() {
    let (mut h, group, _, _) = host_with_group();
    h.submit(SessionOp::SetDrawer {
        group,
        open: true,
        occupant: Some("tool:yazi".into()),
    })
    .unwrap();

    let DrawerPlan::Launch(ticket) = h.drawer_plan(group, |id| id == "tool:yazi").unwrap() else {
        panic!("the open drawer should launch");
    };
    assert!(
        h.drawer_plan(group, |id| id == "tool:yazi").is_none(),
        "a second concurrent request must not launch another PTY"
    );

    h.finish_drawer_launch(&ticket, "drawer-pty".into())
        .expect("the current launch claims the slot");
    assert_eq!(
        h.model().group(group).unwrap().drawer.session.as_deref(),
        Some("drawer-pty")
    );
    assert!(matches!(
        h.drawer_plan(group, |_| true),
        Some(DrawerPlan::Attach(DrawerAttachment { session, .. })) if session == "drawer-pty"
    ));
}

#[test]
fn detaching_one_drawer_client_keeps_the_shared_session_and_other_attachment() {
    let (mut h, group, _, _) = host_with_group();
    h.submit(SessionOp::SetDrawer {
        group,
        open: true,
        occupant: None,
    })
    .unwrap();
    let DrawerPlan::Launch(ticket) = h.drawer_plan(group, |_| true).unwrap() else {
        panic!("the open drawer should launch");
    };
    h.finish_drawer_launch(&ticket, "shared-drawer".into())
        .unwrap();
    let attachment = DrawerAttachment {
        group,
        worktree: "/w".into(),
        occupant: "files".into(),
        session: "shared-drawer".into(),
        visible: true,
    };
    h.attach_drawer_client(10, attachment.clone());
    h.attach_drawer_client(20, attachment.clone());

    assert_eq!(h.detach_drawer_client(10, group), Some(attachment));
    assert_eq!(h.detach_drawer_client(10, group), None);
    assert_eq!(
        h.drawer_attachments.session(20, group),
        Some("shared-drawer")
    );
    assert_eq!(
        h.model().group(group).unwrap().drawer.session.as_deref(),
        Some("shared-drawer")
    );
}

#[test]
fn stale_drawer_launch_returns_kill_cleanup_without_claiming_the_slot() {
    let (mut h, group, _, _) = host_with_group();
    h.submit(SessionOp::SetDrawer {
        group,
        open: true,
        occupant: None,
    })
    .unwrap();
    let DrawerPlan::Launch(ticket) = h.drawer_plan(group, |_| true).unwrap() else {
        panic!("the open drawer should launch");
    };
    h.submit(SessionOp::SetDrawer {
        group,
        open: true,
        occupant: Some("tool:yazi".into()),
    })
    .unwrap();

    let (error, cleanup) = h
        .finish_drawer_launch(&ticket, "stale-drawer".into())
        .expect_err("a launch for the previous occupant must be rejected");
    assert!(matches!(error, OpError::DrawerOccupantConflict(_)));
    assert!(matches!(
        cleanup,
        AuthorityEffect::ReleaseDrawer { session, mode: ReleaseMode::Kill, .. }
            if session == "stale-drawer"
    ));
    assert_eq!(h.model().group(group).unwrap().drawer.session, None);
}

#[test]
fn drawer_exit_clears_only_the_matching_recorded_session() {
    let (mut h, group, _, _) = host_with_group();
    h.submit(SessionOp::SetDrawer {
        group,
        open: true,
        occupant: None,
    })
    .unwrap();
    let DrawerPlan::Launch(ticket) = h.drawer_plan(group, |_| true).unwrap() else {
        panic!("the open drawer should launch");
    };
    h.finish_drawer_launch(&ticket, "old-drawer".into())
        .unwrap();
    let slot = &h.model().group(group).unwrap().drawer;
    h.author(SessionOp::SetDrawerSession {
        group,
        expected_worktree: Some("/w".into()),
        occupant: None,
        selection_generation: slot.selection_generation,
        session_generation: slot.session_generation,
        expected_session: Some("old-drawer".into()),
        session: Some("replacement-drawer".into()),
    })
    .unwrap();

    assert!(
        h.drawer_session_exited(group, "old-drawer")
            .unwrap()
            .is_none()
    );
    assert_eq!(
        h.model().group(group).unwrap().drawer.session.as_deref(),
        Some("replacement-drawer")
    );
    assert!(
        h.drawer_session_exited(group, "replacement-drawer")
            .unwrap()
            .is_some()
    );
    assert_eq!(h.model().group(group).unwrap().drawer.session, None);
}

/// An authority that lies about one delta's base revision, as a follower that
/// missed a message would see.
struct Skewed(LocalAuthority, bool);

impl SessionAuthority for Skewed {
    fn client(&self) -> ClientId {
        self.0.client()
    }
    fn snapshot(&self) -> SessionModel {
        self.0.snapshot()
    }
    fn next_ids(&self) -> NextIds {
        self.0.next_ids()
    }
    fn submit(&mut self, req: OpRequest) {
        self.0.submit(req)
    }
    fn author(&mut self, op: SessionOp) -> Result<(), OpError> {
        self.0.author(op)
    }
    fn drain(&mut self) -> Vec<AuthorityEvent> {
        let mut events = self.0.drain();
        if self.1 {
            for e in &mut events {
                if let AuthorityEvent::Delta(d) = e {
                    d.base_rev += 7;
                    d.rev += 7;
                }
            }
        }
        events
    }
}

#[test]
fn a_delta_that_does_not_follow_is_repaired_from_the_authoritys_snapshot() {
    let mut h = SessionHost::with_authority(Box::new(Skewed(LocalAuthority::new(), true)));
    let ids = NextIds {
        group: h.mint_group().unwrap(),
        tab: h.mint_tab().unwrap(),
        pane: h.mint_pane().unwrap(),
    };
    let group = worktree_group(ids, "/w", "/r", false, PaneSlot::default());
    h.submit(SessionOp::AddGroup {
        group,
        activate: true,
    })
    .unwrap();
    assert_eq!(
        h.model(),
        &h.authority.snapshot(),
        "after the repair the replica is the authority's model"
    );
    assert_eq!(h.model().groups.len(), 1);
    assert_eq!(h.replica.pending(), 0);
}

#[test]
fn the_view_moves_without_a_single_op() {
    let (mut h, g, t1, p1) = host_with_group();
    let (tab, pane) = (h.mint_tab().unwrap(), h.mint_pane().unwrap());
    let out = h
        .submit(SessionOp::AddTab {
            group: g,
            tab,
            pane,
            title: None,
            slot: PaneSlot::default(),
        })
        .unwrap();
    let t2 = out.real(tab);
    let rev = h.model().rev;
    h.navigate(Navigate::Tab { group: g, tab: t1 });
    h.navigate(Navigate::ClickPane(p1));
    h.navigate(Navigate::Tab { group: g, tab: t2 });
    assert_eq!(h.model().rev, rev, "an independent view sends nothing");
    let (tabs, active) = h.project();
    assert_eq!((tabs.len(), tabs[active].id), (2, t2));
    h.navigate(Navigate::Tab { group: g, tab: t1 });
    assert_eq!(h.project().0[h.project().1].id, t1);
}

#[test]
fn zoom_is_this_clients_own_and_shows_one_pane() {
    let (mut h, _, _, p) = host_with_group();
    let q = split(&mut h, p, Dir::Row);
    let rev = h.model().rev;
    assert_eq!(h.zoom(), Grow::Tiled);
    assert_eq!(h.cycle_zoom(), Some(Grow::Maximized));
    let (tabs, active) = h.project();
    assert_eq!(
        tabs[active].tree,
        CenterTree::single(q),
        "the focused pane alone"
    );
    assert_eq!(
        h.shown_panes().len(),
        2,
        "the hidden pane is still attached"
    );
    assert_eq!(h.cycle_zoom(), Some(Grow::Fullscreen));
    assert_eq!(h.cycle_zoom(), Some(Grow::Tiled));
    assert_eq!(h.project().0[0].tree.pane_ids().len(), 2);
    assert_eq!(h.model().rev, rev, "zoom never reaches the shared model");
}

#[test]
fn a_splitter_drag_is_one_apply_layout_and_nothing_when_nothing_moved() {
    let (mut h, _, tab, p) = host_with_group();
    split(&mut h, p, Dir::Row);
    let rev = h.model().rev;
    h.begin_drag(tab);
    assert!(h.dragging());
    assert!(h.end_drag().unwrap().is_none(), "no movement, no op");
    assert_eq!(h.model().rev, rev);
    h.begin_drag(tab);
    if let Some(CenterTree::Split { children, .. }) = h.drag_tree() {
        children[0].weight = 3.0;
    }
    assert_eq!(
        h.project().0[0].tree.pane_ids().len(),
        2,
        "the preview is what is drawn"
    );
    let weights = |h: &SessionHost| match &h.project().0[0].tree {
        CenterTree::Split { children, .. } => children.iter().map(|b| b.weight).collect::<Vec<_>>(),
        other => panic!("{other:?}"),
    };
    assert_eq!(weights(&h)[0], 3.0);
    let out = h.end_drag().unwrap().expect("the drag is committed");
    assert!(out.changed());
    assert_eq!(h.model().rev, rev + 1, "one op for the whole drag");
    assert_eq!(
        weights(&h)[0],
        3.0,
        "the model holds what the preview showed"
    );
    assert!(!h.dragging());
}

#[test]
fn closing_the_last_tab_closes_its_group_and_detaches() {
    let (mut h, g, t, _) = host_with_group();
    assert!(
        matches!(h.close_tab_op(t), Some(SessionOp::CloseGroup { group, mode: ReleaseMode::Detach }) if group == g)
    );
    let (tab, pane) = (h.mint_tab().unwrap(), h.mint_pane().unwrap());
    h.submit(SessionOp::AddTab {
        group: g,
        tab,
        pane,
        title: None,
        slot: PaneSlot::default(),
    })
    .unwrap();
    assert!(
        matches!(h.close_tab_op(t), Some(SessionOp::CloseTab { tab, policy: ClosePolicy::Interactive }) if tab == t)
    );
    let op = h.close_tab_op(t).unwrap();
    h.submit(op).unwrap();
    let last = h.model().groups[0].tabs[0].id;
    let op = h.close_tab_op(last).unwrap();
    let out = h.submit(op).unwrap();
    assert!(h.model().groups.is_empty());
    assert!(out.authority.iter().any(|e| matches!(
        e,
        AuthorityEffect::Release {
            mode: ReleaseMode::Detach,
            ..
        }
    )));
    assert!(h.project().0.is_empty());
}

#[test]
fn close_focused_closes_a_pane_of_a_split_tab_and_the_tab_otherwise() {
    let (mut h, _, t, p) = host_with_group();
    assert!(
        matches!(h.close_focused_op(), Some(SessionOp::CloseGroup { .. })),
        "the only pane of the only tab"
    );
    let q = split(&mut h, p, Dir::Row);
    assert!(
        matches!(h.close_focused_op(), Some(SessionOp::ClosePane { pane }) if pane == q),
        "the focused pane of the split tab"
    );
    let _ = t;
}

#[test]
fn a_saved_session_resumes_with_its_view_and_a_bad_document_is_refused() {
    let (mut h, g, _, p) = host_with_group();
    let q = split(&mut h, p, Dir::Row);
    h.cycle_zoom();
    h.submit(SessionOp::PromotePaneToPin { pane: q }).unwrap();
    h.submit(SessionOp::TogglePinStrip).unwrap();
    h.submit(SessionOp::GrowPinStrip).unwrap();
    let doc = h.persisted(vec![q]);
    let (back, interactive) = SessionHost::restore(&doc).expect("a saved session loads");
    assert_eq!(back.model(), h.replica.confirmed());
    assert_eq!(interactive, [q]);
    assert_eq!(back.view().group, Some(g));
    assert_eq!(
        back.zoom(),
        Grow::Maximized,
        "the view comes back as it was"
    );
    assert_eq!(back.pin_strip().panes, [q]);
    assert_eq!(back.pin_strip().selected, Some(q));
    assert!(!back.pin_strip().visible);
    // The shared model owns the ratio: a restored view reads it from there
    // (the host's own local copy is only refreshed by the app after an
    // accepted operation, which this test does not run).
    assert_eq!(back.pin_strip().ratio, h.model().pin_strip_ratio);
    assert!((back.pin_strip().ratio - 0.28).abs() < 1e-6);
    assert!(SessionHost::restore("not json").is_none());
    assert!(
        SessionHost::restore("{}").is_none(),
        "a document without a model is not a session"
    );
    // A model that breaks an invariant is never half-loaded.
    let mut p: PersistedSession = serde_json::from_str(&doc).unwrap();
    p.model.groups[0].active_tab = 99;
    assert!(SessionHost::restore(&serde_json::to_string(&p).unwrap()).is_none());
    // New panes after a resume get fresh ids: the counters came back too.
    let (mut back, _) = SessionHost::restore(&doc).unwrap();
    let new = back.mint_pane().unwrap();
    let out = back
        .submit(SessionOp::SplitPane {
            pane: p_first(&back),
            dir: Dir::Col,
            new,
            slot: PaneSlot::default(),
        })
        .unwrap();
    assert!(out.real(new) > q);
}

#[test]
fn pre_strip_session_documents_restore_with_an_empty_default_strip() {
    let (h, _, _, _) = host_with_group();
    let mut doc: serde_json::Value = serde_json::from_str(&h.persisted(Vec::new())).unwrap();
    doc.as_object_mut().unwrap().remove("pin_strip");
    let (restored, _) = SessionHost::restore(&doc.to_string()).unwrap();
    assert_eq!(
        restored.pin_strip(),
        &super::super::pin_strip::PinStripState::default()
    );
}

fn p_first(h: &SessionHost) -> PaneId {
    h.model().groups[0].tabs[0].first_pane().unwrap()
}

#[test]
fn every_preset_lays_out_exactly_the_panes_it_is_given() {
    for n in 1..=9u32 {
        let panes: Vec<PaneId> = (1..=n).collect();
        for name in LAYOUT_PRESETS {
            let tree = preset_tree(name, &panes).unwrap_or_else(|| panic!("{name}"));
            let mut got = tree.pane_ids();
            got.sort_unstable();
            assert_eq!(got, panes, "{name} over {n} panes");
        }
    }
    assert!(preset_tree("nope", &[1, 2]).is_none());
    assert!(preset_tree("grid", &[]).is_none());
}

#[test]
fn a_layout_exports_and_imports_onto_the_panes_a_tab_has() {
    let tree = preset_tree("main-left", &[10, 11, 12]).unwrap();
    let text = serde_json::to_string(&tree).unwrap();
    let mut next = 100;
    let (imported, new) = import_tree(&text, &[1, 2, 3], || {
        next += 1;
        Ok(next)
    })
    .unwrap();
    assert!(new.is_empty());
    assert_eq!(
        imported.pane_ids(),
        [1, 2, 3],
        "the leaves are the panes the tab already has, in order"
    );
    // More leaves than panes: the extras are new panes.
    let (imported, new) = import_tree(&text, &[1], || {
        next += 1;
        Ok(next)
    })
    .unwrap();
    assert_eq!(new.len(), 2);
    assert_eq!(imported.pane_ids().len(), 3);
}

#[test]
fn a_layout_that_cannot_be_applied_says_why() {
    let tree = preset_tree("even-columns", &[1, 2]).unwrap();
    let text = serde_json::to_string(&tree).unwrap();
    let err = import_tree(&text, &[1, 2, 3], || Ok(9)).unwrap_err();
    assert!(err.contains("close some first"), "{err}");
    assert!(
        import_tree("garbage", &[1], || Ok(9))
            .unwrap_err()
            .contains("not a layout")
    );
    let wide = preset_tree("even-columns", &(1..=40).collect::<Vec<_>>()).unwrap();
    let err = import_tree(&serde_json::to_string(&wide).unwrap(), &[1], || Ok(9)).unwrap_err();
    assert!(err.contains("more than a tab holds"), "{err}");
}

#[test]
fn resize_and_swap_are_ops_on_ids_the_client_resolved() {
    let (mut h, _, _, p) = host_with_group();
    let q = split(&mut h, p, Dir::Row);
    let before = h.project().0[0].tree.clone();
    h.submit(SessionOp::ResizePane {
        pane: q,
        dir: Move::Left,
        drag: false,
    })
    .unwrap();
    assert_ne!(h.project().0[0].tree, before, "the split moved");
    h.submit(SessionOp::SwapPanes { a: p, b: q }).unwrap();
    assert_eq!(
        h.project().0[0].tree.pane_ids(),
        [q, p].map(|x| x),
        "the panes traded places"
    );
}

#[test]
fn persisted_session_round_trips_with_a_version() {
    let (mut h, _, _, pane) = host_with_group();
    h.author(SessionOp::SetPaneSession {
        pane,
        session: "sess-a".into(),
    })
    .unwrap();
    let doc = h.persisted(vec![pane]);
    let (restored, interactive) = SessionHost::restore(&doc).unwrap();
    assert_eq!(interactive, vec![pane]);
    assert_eq!(restored.model(), h.model());
    assert!(doc.contains("\"version\":1"));
}

#[test]
fn restore_prunes_vanished_sessions_and_collapses_their_panes() {
    let (mut h, _, _, first) = host_with_group();
    let second = split(&mut h, first, Dir::Row);
    h.author(SessionOp::SetPaneSession {
        pane: first,
        session: "still-here".into(),
    })
    .unwrap();
    h.author(SessionOp::SetPaneSession {
        pane: second,
        session: "gone".into(),
    })
    .unwrap();
    let doc = h.persisted(vec![first, second]);
    let existing = HashSet::from(["still-here".to_string()]);
    let (restored, interactive, dropped) = restore_persisted_session(&doc, &existing).unwrap();
    let panes = restored.model().groups[0].tabs[0].tree.pane_ids();
    assert_eq!(panes, vec![first]);
    assert_eq!(interactive, vec![first]);
    assert_eq!(dropped, 1);
}

#[test]
fn corrupt_old_and_oversized_documents_are_ignored() {
    let existing = HashSet::new();
    assert!(restore_persisted_session("{", &existing).is_none());
    let old = r#"{"version":0,"model":{},"view":{},"interactive":[]}"#;
    assert!(restore_persisted_session(old, &existing).is_none());
    let huge = "x".repeat(MAX_PERSISTED_SESSION_BYTES + 1);
    assert!(restore_persisted_session(&huge, &existing).is_none());
    assert!(storable_session_document(false, &huge).is_none());
}

#[test]
fn a_document_of_another_version_or_with_a_broken_model_is_ignored() {
    let (mut h, _, _, pane) = host_with_group();
    h.author(SessionOp::SetPaneSession {
        pane,
        session: "s".into(),
    })
    .unwrap();
    let existing = HashSet::from(["s".to_string()]);
    let doc = h.persisted(vec![pane]);
    assert!(restore_persisted_session(&doc, &existing).is_some());
    let mut p: PersistedSession = serde_json::from_str(&doc).unwrap();
    for version in [0, PERSISTED_SESSION_VERSION + 1] {
        p.version = version;
        let other = serde_json::to_string(&p).unwrap();
        assert!(
            restore_persisted_session(&other, &existing).is_none(),
            "version {version}"
        );
        assert!(SessionHost::restore(&other).is_none(), "version {version}");
    }
    p.version = PERSISTED_SESSION_VERSION;
    p.model.groups[0].active_tab = 99;
    assert!(restore_persisted_session(&serde_json::to_string(&p).unwrap(), &existing).is_none());
    assert!(restore_persisted_session("", &existing).is_none());
    assert!(restore_persisted_session("null", &existing).is_none());
    assert!(
        restore_persisted_session(r#"{"version":1,"model":{"groups":"x"}}"#, &existing).is_none()
    );
}

#[test]
fn the_storage_key_never_carries_a_token_and_differs_per_daemon_origin() {
    let key = layout_storage_key("https://daemon.example:444");
    // A bearer token is never an input; even one pasted into an origin is
    // only ever hashed.
    let hostile = layout_storage_key("https://daemon.example:444/?token=s3cret");
    assert!(!key.contains("s3cret") && !hostile.contains("s3cret"));
    assert_ne!(key, hostile);
    assert_eq!(
        key.len(),
        "thegn.layout.v1:".len() + 16,
        "a fixed-width hash: {key}"
    );
    for origin in [
        "https://a.example",
        "https://a.example:8443",
        "http://a.example",
        "https://b.example",
    ] {
        assert_ne!(layout_storage_key(origin), key, "{origin}");
    }
}

#[test]
fn a_layout_larger_than_the_cap_is_refused_at_the_boundary() {
    let exactly = "x".repeat(MAX_PERSISTED_SESSION_BYTES);
    let over = "x".repeat(MAX_PERSISTED_SESSION_BYTES + 1);
    assert!(storable_session_document(false, &exactly).is_some());
    assert!(storable_session_document(false, &over).is_none());
}

#[test]
fn layout_storage_key_is_stable_and_daemon_scoped() {
    let key = layout_storage_key("https://daemon.example:444");
    assert_eq!(key, layout_storage_key("https://daemon.example:444"));
    assert_ne!(key, layout_storage_key("https://other.example:444"));
    assert!(key.starts_with("thegn.layout.v1:"));
    assert!(!key.contains("token"));
}

#[test]
fn demo_mode_never_stores_a_layout() {
    assert!(storable_session_document(true, "{}").is_none());
    assert_eq!(storable_session_document(false, "{}"), Some("{}"));
}
